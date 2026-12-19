using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Threading;
using System.Windows.Forms;
using Hd820GameBridge.Reviewer;

namespace Hd820GameBridge {
 internal sealed partial class MainForm {
  ApprovedPorts approved=new ApprovedPorts();
  readonly RecoveryBudget recoveryBudget=new RecoveryBudget();
  readonly Stopwatch recoveryClock=Stopwatch.StartNew();
  bool historyReadable=true,recovering,manualSelection,cancelConnecting,showingProposal;
  bool waitingDeviceNotification;
  string confirmedOutput,notifiedProposal;
  AudioEndpoint proposedOutput;
  DateTime deviceChangedDue=DateTime.MaxValue;
  RouteGuard routeFence,beforeSession;
  int successfulRecoveries;
  void ShowStreamStatus(){
   if(engine==null)return;
   if(testMode){status.Text="正在测试 · "+engine.CurrentTestChannel;details.Text="按顺序检查六路音箱。测试结束后保持停止。";return;}
   string mode=!engine.LowLatencyEnabled?"标准":engine.ReserveActive?"FPS 抗抖动":"FPS";
   string capture=engine.CapturePacing=="WASAPI 事件"?"事件采集":"兼容轮询";
   status.Text="游戏 5.1 正在运行"+(successfulRecoveries>0?"   ·   已恢复 "+successfulRecoveries+" 次":"");
   details.Text=engine.SourceFormat+"   ·   "+capture+"   ·   "+(engine.BassEnabled?"补低音 "+(engine.BassLevel*100).ToString("F0")+"%":"原始低音")+
    "\r\n"+mode+"   ·   输出排队均值 "+engine.MeanPaddingMs.ToString("F1")+" ms   ·   欠载 "+engine.Underruns+"   ·   丢包 "+engine.DroppedBursts+"   ·   跳过 PCM "+engine.DroppedInputFrames+" 帧";
  }
  void LoadPortHistory(){
   confirmedOutput=preferredOutput;
   try{approved=ApprovedPorts.Load(Program.Root);}
   catch(Exception ex){
    historyReadable=false;AddLog("端口记录不可读，已保留原文件。仅按已选 ID 连接。"+ex.Message);
   }
  }
  void ConfirmWorkingPort(BridgeEngine created){
   var destination=output.SelectedItem as AudioEndpoint;
   if(destination==null || destination.Id!=created.OutputId)return;
   confirmedOutput=preferredOutput=destination.Id;
   manualSelection=false;
   try{
    if(historyReadable && approved.Remember(destination)){
     RuntimeConfig.AtomicWrite(ApprovedPorts.Location(Program.Root),approved.Serialize());
     AddLog("已记住这个数字输出端口 · "+destination.PortLabel);
    }
   }catch(Exception ex){AddLog("端口记录未保存，本次连接继续运行。"+ex.Message);}
  }
  protected override void WndProc(ref Message message){
   // DBT_DEVNODES_CHANGED, DEVICEARRIVAL and DEVICEREMOVECOMPLETE. Do not touch audio in WndProc.
   if(message.Msg==0x0219 && (message.WParam.ToInt64()==7 || message.WParam.ToInt64()==0x8000 || message.WParam.ToInt64()==0x8004))
    deviceChangedDue=DateTime.UtcNow.AddMilliseconds(850);
   base.WndProc(ref message);
  }
  void CheckDeviceChange(){
   if(deviceChangedDue>DateTime.UtcNow || busy || showingProposal || diagnosticBusy || source.PopupOpen || output.PopupOpen)return;
   deviceChangedDue=DateTime.MaxValue;
   if(engine!=null || exitRequested)return;
   if(autoStartPending){if(waitingDeviceNotification || nextAutoStart>DateTime.UtcNow.AddSeconds(2))nextAutoStart=DateTime.UtcNow;return;}
   if(Visible || proposedOutput!=null)RefreshSafely();
  }
  void RefreshSafely(){try{RefreshDevices();}catch(Exception error){AddLog("刷新设备失败。"+error.Message);}}
  void SelectionEdited(bool isOutput){
   CancelWaiting();
   if(isOutput){manualSelection=true;proposedOutput=null;output.PlaceholderText="请确认并选择 HD820 数字输出";}
   errorState=false;status.Text="已选择设备，启动成功后记住输出";
   SavePreferences();SetButtons();
  }
  void CancelWaiting(){
   autoStartPending=false;recovering=false;routeFence=null;waitingDeviceNotification=false;pendingStablePort=null;
  }
  void ManualStart(bool testing){
   if(exitRequested || busy || diagnosticBusy || engine!=null || showingProposal)return;
   if(!testing && proposedOutput!=null && output.SelectedItem==null){
    var proposed=proposedOutput;
    showingProposal=true;DialogResult answer;
    try{
     answer=MessageBox.Show(this,"刚接入的数字输出与已用声卡型号相同，但 Windows 分配了新编号。\r\n\r\n"+
      proposed.ToString()+"\r\n\r\n确认这是连接 HD820 的 USB 数字输出吗？确认后将启动 5.1，成功后记住此端口。","确认新的 HD820 端口",
      MessageBoxButtons.YesNo,MessageBoxIcon.Question,MessageBoxDefaultButton.Button2);
    }finally{showingProposal=false;}
    if(answer!=DialogResult.Yes || exitRequested || busy || engine!=null || IsDisposed || Disposing)return;
    int chosen=output.Items.IndexOf(proposed);
    if(chosen<0){RefreshSafely();return;}
    output.SelectedIndex=chosen;
   }
   CancelWaiting();recoveryBudget.Clear();StartBridge(testing);
  }
  void ManualStop(){
   CancelWaiting();
   if(busy){
    if(!stoppingBridge){cancelConnecting=true;startupCancellation.Set();status.Text="正在取消连接…";}
    SetButtons();return;
   }
   if(engine!=null){BeginRelease(false);return;}
   status.Text="已取消等待，保持当前输出";errorState=false;SetButtons();
  }
  void RefreshDevices(){
   if(engine!=null || busy || showingProposal || source.PopupOpen || output.PopupOpen)return;
   ApplyEndpoints(AudioApi.ForSelection());
  }
  void ApplyEndpoints(List<AudioEndpoint> endpoints){
   AudioEndpoint selectedSource=RuntimeConfig.Select(endpoints,true,preferredSource);
   var choice=approved.Choose(endpoints,preferredOutput);
   // Do not substitute an alias for a device the user has just picked by hand.
   var selectedOutput=manualSelection?RuntimeConfig.Select(endpoints,false,preferredOutput):choice.Target;
   proposedOutput=!manualSelection?choice.Proposal:null;
   bool wasLoading=loadingPreferences;loadingPreferences=true;
   try{
    source.SelectedIndex=output.SelectedIndex=-1;source.Items.Clear();output.Items.Clear();
    foreach(var endpoint in endpoints.Where(RuntimeConfig.IsSource))source.Items.Add(endpoint);
    foreach(var endpoint in endpoints.Where(RuntimeConfig.IsOutput))output.Items.Add(endpoint);
    source.SelectedIndex=selectedSource==null?-1:source.Items.IndexOf(selectedSource);
    output.SelectedIndex=selectedOutput==null?-1:output.Items.IndexOf(selectedOutput);
    string prompt="请手动确认并选择 HD820 数字输出";
    if(proposedOutput!=null)prompt="新 USB 端口 · "+proposedOutput.PortLabel+"，请点击「确认新端口」";
    else if(choice.Ambiguous)prompt="有多台同型号设备，请手动选择数字输出";
    else if(choice.Conflict)prompt="端口硬件信息变更，请核实后手动选择";
    else if(!String.IsNullOrEmpty(preferredOutput))prompt="已选数字输出离线，等待重新接入";
    output.PlaceholderText=prompt;
    source.Invalidate();output.Invalidate();
   }finally{loadingPreferences=wasLoading;}
   if(proposedOutput!=null || choice.Ambiguous || choice.Conflict){
    string key=proposedOutput!=null?proposedOutput.Id:"ambiguous";
    status.Text=proposedOutput!=null?"检测到新的 USB 端口":"请手动核实 HD820 数字输出";
    details.Text=proposedOutput!=null?"确认连接的是 HD820 后，点击「确认新端口」。\r\n确认前不会发送 AC3。连接成功后会记住这个端口。":
     "请选择连接 HD820 的数字输出。多台同型号设备同时在线时，请先核对端口。";
    if(notifiedProposal!=key){
     notifiedProposal=key;AddLog(status.Text);
     if(autoStartPending && !Visible)tray.ShowBalloonTip(5000,"HD820 需要确认",status.Text+"。点击打开助手。",ToolTipIcon.Info);
    }
   }else{
    if(notifiedProposal!=null){
     if(!autoStartPending)status.Text="已刷新设备";
     details.Text="已确认过的数字输出可以自动重连。";
    }
    notifiedProposal=null;
   }
   SetButtons();
  }
  void SetButtons(){
   bool running=engine!=null,canEdit=!busy && !running && !exitRequested;
   bool canStart=canEdit && !diagnosticBusy && source.SelectedItem!=null;
   bool propose=proposedOutput!=null && output.SelectedItem==null;
   source.Enabled=output.Enabled=canEdit;
   start.Text=propose?"确认新端口":"启动游戏 5.1";
   start.Enabled=canStart && (output.SelectedItem!=null || propose);
   test.Enabled=canStart && output.SelectedItem!=null;
   stop.Text=busy && !stoppingBridge?"取消连接":!running && autoStartPending?"取消等待":"停止并恢复输出";
   stop.Enabled=!stoppingBridge && !exitRequested && !cancelConnecting && (busy || running || autoStartPending);
   refresh.Enabled=restore.Enabled=canEdit && !diagnosticBusy;
   diagnose.Enabled=!busy && !diagnosticBusy && !exitRequested;
   startupToggle.Enabled=startupStateKnown && !busy && !exitRequested;
   trayStart.Enabled=start.Enabled;trayStop.Enabled=stop.Enabled;trayStart.Text=start.Text;trayStop.Text=stop.Text;
   UpdateTray();UpdatePill();
  }

  string pendingStablePort;
  void TryAutoStart(){
   if(!autoStartPending || exitRequested || busy || diagnosticBusy || engine!=null || showingProposal ||
      source.PopupOpen || output.PopupOpen || DateTime.UtcNow<nextAutoStart)return;
   bool dormant=DateTime.UtcNow>=autoStartDeadline;
   nextAutoStart=DateTime.UtcNow.AddSeconds(dormant?30:3);
   try{
    if(!recovering && routeFence==null)routeFence=RouteGuard.Read();
    if(!recovering && dormant && String.IsNullOrWhiteSpace(confirmedOutput)){
     StopWaiting("首次使用请手动确认 HD820 数字输出。",false);return;
    }
    RefreshDevices();
    var candidate=output.SelectedItem as AudioEndpoint;
    if(source.SelectedItem==null || candidate==null){
     pendingStablePort=null;
     if(notifiedProposal==null){
      status.Text=source.SelectedItem==null?"等待 5.1 入口就绪…":"等待已确认的 HD820 端口…";
      details.Text=source.SelectedItem==null?"请检查 Voicemeeter Input 是否启用并设为 5.1 或 7.1、48 kHz。":
       "请检查 USB 连接和供电。重新接入已用端口后会自动尝试连接。";
     }
     if(dormant && !waitingDeviceNotification){
      waitingDeviceNotification=true;
      AddLog("设备尚未就绪，已降低检查频率。重新接入已用端口后会继续，点击「取消等待」可停止。");
     }
     SetButtons();return;
    }
    // Two independent snapshots after a USB change avoid racing partial endpoint creation.
    if((recovering || candidate.Id!=preferredOutput || waitingDeviceNotification) && pendingStablePort!=candidate.Id){
     pendingStablePort=candidate.Id;nextAutoStart=DateTime.UtcNow.AddMilliseconds(650);status.Text="正在确认数字输出是否就绪…";return;
    }
    if(recovering || routeFence!=null){
     if(routeFence==null || !routeFence.Matches(RouteGuard.Read())){StopWaiting("默认输出已更改，已取消自动重连。",false);return;}
    }
    waitingDeviceNotification=false;
    if((recovering || candidate.Id!=preferredOutput) && !recoveryBudget.TrySpend(recoveryClock.ElapsedMilliseconds)){
     StopWaiting("短时间内已尝试重连 3 次，请检查 USB 线和供电后手动启动。",true);return;
    }
    if(candidate.Id!=preferredOutput)AddLog("已找到此前使用的同型号数字输出 · "+candidate.PortLabel);
    StartBridge(false);
   }catch(Exception error){
    if(dormant){StopWaiting("无法读取音频设备，请运行无声检查。"+error.Message,true);return;}
    AddLog("设备尚未就绪。"+error.Message);
   }
  }
  void StopWaiting(string message,bool warning){
   CancelWaiting();errorState=warning;status.Text=message;AddLog(message);SetButtons();
   if(warning && !Visible)tray.ShowBalloonTip(5000,"HD820 已暂停重连",message,ToolTipIcon.Warning);
  }
  void ScheduleRecovery(RouteGuard guard){
   if(exitRequested || IsDisposed || engine!=null || stoppingBridge || guard==null)return;
   long now=recoveryClock.ElapsedMilliseconds;
   if(recoveryBudget.Count(now)>=RecoveryBudget.Maximum){
    StopWaiting("两分钟内重连已达 3 次，请检查 USB 线和供电后手动启动。",true);return;
   }
   if(!recovering)autoStartDeadline=DateTime.UtcNow.AddMinutes(2);
   autoStartPending=true;recovering=true;routeFence=guard;
   waitingDeviceNotification=false;pendingStablePort=null;
   nextAutoStart=DateTime.UtcNow.AddMilliseconds(recoveryBudget.Delay(now));
   status.Text="等待 HD820 恢复连接…";details.Text="只自动连接已确认的数字输出。可按「取消等待」停止重连。";
   AddLog("已释放旧音频流，等待已确认的设备。");
   if(!Visible && recoveryBudget.Count(now)==0)tray.ShowBalloonTip(3000,"HD820 连接中断","正在等待已确认的 USB 数字输出。",ToolTipIcon.Info);
   SetButtons();
  }
  void HandleStreamFault(){
   if(engine==null || busy || exitRequested)return;
   var current=engine;
   bool retry=!testMode && AudioFault.Retryable(current.Issue);
   AddLog("链路中断（"+current.Issue+"）。"+current.Error);
   BeginRelease(retry);
  }
  static string EndStats(BridgeEngine current){
   return "结束统计：采集 "+current.CapturedFrames+" PCM帧；编码 "+current.EncodedBursts+" AC3包；输出 "+
    current.RenderedBursts+"包；欠载 "+current.Underruns+"；丢包 "+current.DroppedBursts+
    "；采集间断 "+current.Discontinuities+"；低音限幅 "+current.BassInfo;
  }
  // The GUI continues pumping while drivers and the child process drain.
  // Retain ownership on timeout. A second engine can never open over the first.
  void BeginRelease(bool retry){
   if(stoppingBridge || busy || engine==null)return;
   var current=engine;bool faulted=current.Error!=null;var expected=beforeSession;
   busy=stoppingBridge=true;timer.Stop();status.Text="正在释放音频设备…";SetButtons();
   var worker=new Thread(delegate(){
    bool released=false;RouteGuard guard=null;string note=null;
    bool ownRoute=false;
    if(retry)try{ownRoute=new RouteGuard(current.SourceId,current.SourceId).Matches(RouteGuard.Read());}catch{}
    try{
     try{current.Dispose();}
     catch(TimeoutException){
      if(exitRequested)throw;
      // A hot-unplugged driver may release just after the first bounded join.
      // Retry on the same owner. No new session is opened until this succeeds.
      AddLog("设备释放较慢，等待旧连接完全结束。");
      current.Dispose();
     }
     released=true;SaveTelemetry();AddLog(EndStats(current));
    }
    catch(Exception ex){note="音频资源尚未释放，请稍后再点停止。"+ex.Message;}
    try{
     AddLog(RoutingSnapshot.Restore());
     if(retry && released){
      if(ownRoute && expected!=null && expected.Matches(RouteGuard.Read()))guard=expected;
      else note="默认输出已改变，已保留当前选择。请手动启动 5.1。";
     }
    }catch(Exception ex){note="恢复输出失败。"+ex.Message;guard=null;}
    try{BeginInvoke((Action)delegate{
     if(released && Object.ReferenceEquals(current,engine)){engine=null;beforeSession=null;}
     busy=stoppingBridge=false;cancelConnecting=false;
     if(exitRequested){Close();return;}
     errorState=!released || note!=null || faulted;
     status.Text=note??(faulted?"连接已中断，请检查音频设备":"已停止，输出已释放");
     details.Text=faulted?current.Error:"可选择其他端口，或再次启动游戏 5.1。";
     if(note!=null)AddLog(note);
     channelMeter.SetSnapshot(null);
     if(retry && released && guard!=null && note==null)ScheduleRecovery(guard);
     else{
      CancelWaiting();SetButtons();
      if(released)RefreshSafely();
      if(faulted && !Visible)tray.ShowBalloonTip(4000,"HD820 5.1 已停止",note??current.Error,ToolTipIcon.Warning);
     }
    });}catch(InvalidOperationException){}
   });
   worker.IsBackground=true;worker.Name="HD820 stream release";worker.SetApartmentState(ApartmentState.STA);
   try{worker.Start();}catch(Exception error){busy=stoppingBridge=false;errorState=true;AddLog(error.Message);SetButtons();}
  }

  void StartBridge(bool testing){
   if(busy || engine!=null || exitRequested || diagnosticBusy)return;
   var input=source.SelectedItem as AudioEndpoint;
   var destination=output.SelectedItem as AudioEndpoint;
   if(input==null || destination==null)return;
   string ffmpeg;byte[] silence;
   try{ffmpeg=Program.Ffmpeg;silence=Program.Silence;BridgeEngine.ValidateBurst(silence);}
   catch(Exception error){CancelWaiting();errorState=true;status.Text="无法启动，请运行无声检查";AddLog(error.Message);SetButtons();return;}
   bool allowRetry=!testing && !manualSelection && !String.IsNullOrEmpty(confirmedOutput);
   RouteGuard fence=routeFence;
   startupCancellation.Reset();cancelConnecting=false;busy=true;testMode=testing;errorState=false;
   SetButtons();status.Text=recovering?"正在重新连接…":"正在连接…";
   float level=gain.Value/100f;bool enableBass=bassToggle.Checked && !testing;
   float subLevel=bassLevel.Value/100f;bool lowLatency=latencyToggle.Checked;
   var worker=new Thread(delegate(){
    BridgeEngine created=null;bool ownSnapshot=false;RouteGuard original=null;
    try{
     if(!testing){
      original=RouteGuard.Read();
      if(fence!=null && !fence.Matches(original))throw new OperationCanceledException("默认输出已更改，已取消自动重连。");
     }
     // Never open a cached combo item. Re-read both endpoints at the last safe point.
     var live=AudioApi.ForSelection();
     var liveInput=RuntimeConfig.Select(live,true,input.Id);
     var liveOutput=RuntimeConfig.Select(live,false,destination.Id);
     if(liveInput==null || !ApprovedPorts.Same(destination,liveOutput))
      throw new COMException("所选音频设备已断开或发生变化，请核对当前端口。",unchecked((int)0x88890004));
     created=new BridgeEngine(input.Id,destination.Id,ffmpeg,silence,testing);
     lock(lifecycleGate){if(exitRequested || startupCancellation.WaitOne(0))throw new OperationCanceledException("已取消连接。");pendingEngine=created;}
     created.Gain=level;created.BassEnabled=enableBass;created.BassLevel=subLevel;
     created.LowLatencyEnabled=lowLatency;created.Log+=AddLog;created.Start(startupCancellation);
     AddLog(testing?"逐声道测试保留独立输出，不混入补充低音。":created.BassInfo);
     lock(lifecycleGate){
      if(exitRequested || startupCancellation.WaitOne(0))throw new OperationCanceledException("已取消连接。");
      if(!testing){
       if(!original.Matches(RouteGuard.Read()))throw new OperationCanceledException("连接期间默认输出已更改，保留你的选择。");
       RoutingSnapshot.Save(input.Id);ownSnapshot=true;
       if(!String.Equals(original.Console,input.Id,StringComparison.OrdinalIgnoreCase))AudioPolicy.SetDefaultEndpoint(input.Id,AudioPolicy.Role.Console);
       if(!String.Equals(original.Media,input.Id,StringComparison.OrdinalIgnoreCase))AudioPolicy.SetDefaultEndpoint(input.Id,AudioPolicy.Role.Multimedia);
       if(!new RouteGuard(input.Id,input.Id).Matches(RouteGuard.Read()))throw new InvalidOperationException("默认播放入口回读不一致。");
       AddLog("游戏和媒体已使用 5.1 虚拟入口。");
      }
     }
     BeginInvoke((Action)delegate{beforeSession=original;FinishStarted(created,testing);});
    }catch(Exception e){
     LinkIssue reason=created!=null && created.Issue!=LinkIssue.None?created.Issue:AudioFault.Classify(e,false);
     BridgeEngine retained=null;
     if(created!=null)try{created.Dispose();}catch(Exception stopError){retained=created;AddLog(stopError.Message);}
     lock(lifecycleGate){
      if(Object.ReferenceEquals(pendingEngine,created))pendingEngine=retained;
      if(ownSnapshot)try{AddLog(RoutingSnapshot.Restore());}catch(Exception ex){reason=LinkIssue.Fatal;AddLog("恢复失败。"+ex.Message);}
     }
     AddLog(e.Message);
     try{BeginInvoke((Action)delegate{
      if(exitRequested){CleanupPendingEngine();busy=false;Close();return;}
      lock(lifecycleGate){engine=retained;pendingEngine=null;}
      bool cancelled=cancelConnecting || e is OperationCanceledException;
      cancelConnecting=false;busy=false;errorState=!cancelled;
      if(retained==null && !cancelled && allowRetry && AudioFault.Retryable(reason) && original!=null){
       ScheduleRecovery(fence??original);
      }else{
       CancelWaiting();status.Text=retained!=null?"驱动未释放，请点停止或退出助手":cancelled?"连接已取消":"未启动。"+e.Message;
       if(retained==null)RefreshSafely();
       SetButtons();
      }
     });}catch(InvalidOperationException){}
    }
   });
   worker.IsBackground=true;worker.Name="HD820 stream startup";worker.SetApartmentState(ApartmentState.STA);startupWorker=worker;
   try{worker.Start();}catch(Exception error){busy=false;CancelWaiting();errorState=true;status.Text="未能创建启动线程";AddLog(error.Message);SetButtons();}
  }
 }
}
