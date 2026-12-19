// This fixture is compiled in place of WindowsAudio.cs and reviewer/AudioPolicy.cs.
// All USB endpoints and route changes are simulated. A real, local FFmpeg encodes
// synthetic silent six-channel PCM. It cannot open a physical audio device.
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Reflection;
using System.Runtime.InteropServices;
using System.Threading;
using System.Web.Script.Serialization;
using System.Windows.Forms;
using Hd820GameBridge;

namespace Hd820GameBridge.Reviewer {
 public static class AudioPolicy {
  public enum Role { Console=0, Multimedia=1, Communications=2 }
  public static void SetDefaultEndpoint(string endpoint,Role role){
   if((int)role>=2)throw new Exception("unexpected communications change");
   AudioApi.Defaults[(int)role]=endpoint;
  }
 }
}
namespace Hd820GameBridge {
 internal static class AudioApi {
  internal static readonly string[] Defaults={"speakers","speakers","calls"};
  internal const string Source="synthetic-input";
  internal static volatile int Present=1;
  internal static volatile bool Frozen,RejectEvents,SuppressEvents;
  internal static int FailPadding,FailActivate,Active,PeakActive,Opens,Unapproved,Packets;
  internal static readonly ManualResetEvent ReleaseAllowed=new ManualResetEvent(true),StartAllowed=new ManualResetEvent(true);
  internal static volatile bool WaitingForRelease,WaitingForStart;
  internal static AudioEndpoint Port(int n){
   return new AudioEndpoint{Id="{0.0.0.00000000}.{12345678-1234-1234-1234-"+n.ToString("D12")+"}",State=1,Name="Digital",
     Interface="USB PnP Sound Device",FormFactor=8,HardwareKey=@"USB\VID_0D8C&PID_000C&REV_0100&MI_00",DriverSection="USB108X64"};
  }
  internal static List<AudioEndpoint> ForSelection(){
   var list=new List<AudioEndpoint>{new AudioEndpoint{Id=Source,Name="Voicemeeter Input",Interface="Voicemeeter",State=1,DefaultConsole=Defaults[0]==Source,DefaultMultimedia=Defaults[1]==Source,Mix=AudioFormat.Float(6,0x60F)}};
   int now=Present;if(now!=0)list.Add(Port(now));
   var unrelated=Port(99);unrelated.HardwareKey=@"USB\VID_0DB0&PID_DA75&REV_0005&MI_00";unrelated.Interface="Realtek USB Audio";list.Add(unrelated);
   return list;
  }
  internal static List<AudioEndpoint> Endpoints(){return ForSelection();}
  internal static string DefaultId(int role){return Defaults[role];}
  internal static void Release(object o){if(o is FakeClient)((FakeClient)o).Close();}
  internal static void Check(int hr,string action){if(hr<0)throw new COMException(action+" failed 0x"+unchecked((uint)hr).ToString("X8"),hr);}
  internal static IMMDevice Device(string id){return new FakeDevice(id);}
  internal static T Activate<T>(IMMDevice device){
   string id=((FakeDevice)device).Id;
   if(id!=Source){
    if(id!=Port(1).Id && id!=Port(2).Id)Interlocked.Increment(ref Unapproved);
    int fault=Interlocked.Exchange(ref FailActivate,0);
    if(fault!=0)Check(fault,"Activate");
    if(Present==0 || id!=Port(Present).Id)Check(unchecked((int)0x88890004),"disconnected");
   }
   return (T)(object)new FakeClient(id==Source);
  }
  internal static T Service<T>(IAudioClient client){return (T)(object)client;}
 }
 internal sealed class FakeDevice:IMMDevice{
  internal string Id;
  internal FakeDevice(string id){Id=id;}
  public int Activate(ref Guid iid,uint context,IntPtr parameters,out object o){throw new NotSupportedException();}
  public int OpenPropertyStore(uint access,out IntPtr store){throw new NotSupportedException();}
  public int GetId(out string id){id=Id;return 0;}
  public int GetState(out uint state){state=1;return 0;}
 }
 internal sealed class FakeClient:IAudioClient,IAudioCaptureClient,IAudioRenderClient {
  readonly bool source;
  readonly Stopwatch watch=new Stopwatch();
  IntPtr buffer=IntPtr.Zero;
  double padding,previous;
  long packet;
  bool started,renderHeld;
  public FakeClient(bool input){source=input;}
  public int Initialize(int mode,uint flags,long duration,long periodicity,IntPtr format,IntPtr sessionGuid){
   if(source && flags==0x60000 && AudioApi.RejectEvents)return unchecked((int)0x88890008);
   if(!source && (mode!=1 || Marshal.ReadInt16(format)!=0x92))throw new Exception("unsafe endpoint format");
   return 0;
  }
  public int GetBufferSize(out uint frames){frames=source?1920u:3840u;return 0;}
  public int GetStreamLatency(out long latency){latency=200000;return 0;}
  public int GetCurrentPadding(out uint frames){
   frames=0;if(source)return 0;
   int failure=Interlocked.Exchange(ref AudioApi.FailPadding,0);
   if(failure!=0)return failure;
   if(AudioApi.Frozen){frames=3800;return 0;}
   double now=watch.Elapsed.TotalMilliseconds;
   padding=Math.Max(0,padding-(now-previous)*48);previous=now;
   frames=(uint)Math.Ceiling(padding);return 0;
  }
  public int GetMixFormat(out IntPtr format){format=AudioFormat.Float(6,0x60F).Allocate();return 0;}
  public int IsFormatSupported(int mode,IntPtr format,out IntPtr closest){throw new NotSupportedException();}
  public int GetDevicePeriod(out long normal,out long minimum){throw new NotSupportedException();}
  public int SetEventHandle(IntPtr handle){return AudioApi.SuppressEvents?0:unchecked((int)0x80004001);}
  public int GetService(ref Guid iid,out object o){throw new NotSupportedException();}
  public int Reset(){return 0;}
  public int Start(){
   if(!source){
    AudioApi.WaitingForStart=true;
    if(!AudioApi.StartAllowed.WaitOne(4500))throw new Exception("start barrier timed out");
    AudioApi.WaitingForStart=false;
    int active=Interlocked.Increment(ref AudioApi.Active);
    AudioApi.PeakActive=Math.Max(AudioApi.PeakActive,active);Interlocked.Increment(ref AudioApi.Opens);
   }
   started=true;watch.Start();return 0;
  }
  public int Stop(){
   if(started && !source){
    AudioApi.WaitingForRelease=true;AudioApi.ReleaseAllowed.WaitOne(4500);AudioApi.WaitingForRelease=false;
    Interlocked.Decrement(ref AudioApi.Active);
   }
   started=false;return 0;
  }
  public int GetNextPacketSize(out uint frames){frames=watch.ElapsedMilliseconds/10>packet?480u:0u;return 0;}
  public int GetBuffer(out IntPtr data,out uint frames,out uint flags,out ulong position,out ulong qpc){
   data=IntPtr.Zero;frames=480;flags=packet==0?3u:2u;position=(ulong)(packet*480);qpc=0;return 0;
  }
  public int ReleaseBuffer(uint frames){packet++;return 0;}
  public int GetBuffer(uint frames,out IntPtr data){
   if(renderHeld || frames>(source?1920u:1536u))throw new Exception("invalid buffer reservation");
   if(buffer==IntPtr.Zero)buffer=Marshal.AllocHGlobal(1920*24);
   data=buffer;renderHeld=true;return 0;
  }
  public int ReleaseBuffer(uint frames,uint flags){
   if(!renderHeld)throw new Exception("unpaired release");renderHeld=false;
   if(!source){
    if(frames!=1536 || flags!=0)throw new Exception("incomplete AC3");
    var tmp=new byte[6144];Marshal.Copy(buffer,tmp,0,tmp.Length);RealtimeAc3Encoder.ValidateBurst(tmp);
    padding+=frames;Interlocked.Increment(ref AudioApi.Packets);
   }
   return 0;
  }
  public void Close(){if(buffer!=IntPtr.Zero){Marshal.FreeHGlobal(buffer);buffer=IntPtr.Zero;}}
 }
}

internal static class RecoveryIntegrationHarness {
 const BindingFlags Flags=BindingFlags.NonPublic|BindingFlags.Instance|BindingFlags.Public;
 static readonly List<string> checks=new List<string>();
 static MainForm form;
 static object Get(string name){return typeof(MainForm).GetField(name,Flags).GetValue(form);}
 static void Set(string name,object value){typeof(MainForm).GetField(name,Flags).SetValue(form,value);}
 static void Call(string name,params object[] args){typeof(MainForm).GetMethod(name,Flags).Invoke(form,args);}
 static BridgeEngine Engine {get{return (BridgeEngine)Get("engine");}}
 static bool Busy {get{return (bool)Get("busy");}}
 static bool Pending {get{return (bool)Get("autoStartPending");}}
 static bool Live(){return !Busy && Engine!=null && Engine.Running && Engine.EncodedBursts>=5 && Engine.RenderedBursts>=5;}
 static void Check(bool ok,string name){if(!ok)throw new Exception(name);checks.Add(name);}
 static void Await(Func<bool> condition,string name,int limit=8500){
  var time=Stopwatch.StartNew();
  while(!condition() && time.ElapsedMilliseconds<limit){Application.DoEvents();Thread.Sleep(8);}
  Check(condition(),name);
 }
 static void Poll(){Set("nextAutoStart",DateTime.MinValue);Call("TryAutoStart");}
 static void Unplug(){
  AudioApi.Present=0;Interlocked.Exchange(ref AudioApi.FailPadding,unchecked((int)0x80004005));
  Await(()=>!Busy && Pending && Engine==null,"E_FAIL disconnect releases old stream and waits");
 }
 static void RestoreKnown(int n){
  AudioApi.Present=n;Poll();Poll();
  Await(Live,"known port "+n+" starts with real FFmpeg");
 }
 static void Teardown(){
  if(form==null || form.IsDisposed)return;
  Call("RequestExit");var wait=Stopwatch.StartNew();
  while(!form.IsDisposed && wait.ElapsedMilliseconds<5000){Application.DoEvents();Thread.Sleep(10);}
  form.Dispose();
 }
 [STAThread] public static int Main(string[] args){
  try{
   string root=AppDomain.CurrentDomain.BaseDirectory;
   if(!Path.GetFileName(root.TrimEnd('\\')).StartsWith("RecoveryIntegrationHarness",StringComparison.Ordinal) ||
      File.Exists(RoutingSnapshot.PathName) || File.Exists(Path.Combine(root,"bass-settings.txt")))throw new Exception("isolated fixture directory required");
   Directory.CreateDirectory(Path.Combine(root,"logs"));
   File.Copy(args[0],Path.Combine(root,"silence-ac3-640k.spdif"));
   File.WriteAllText(Path.Combine(root,"ffmpeg-path.txt"),args[1]);
   var ports=new ApprovedPorts();ports.Remember(AudioApi.Port(1));ports.Remember(AudioApi.Port(2));
   File.WriteAllText(ApprovedPorts.Location(root),ports.Serialize());
   RuntimeConfig.SavePreferences(root,new[]{"0","38","1","99",AudioApi.Source,AudioApi.Port(1).Id});
   AudioApi.RejectEvents=true;Application.EnableVisualStyles();Application.SetCompatibleTextRenderingDefault(false);
   form=new MainForm(true,false,null,null);
   ((NotifyIcon)Get("tray")).Visible=false;form.Opacity=0;form.StartPosition=FormStartPosition.Manual;form.Location=new System.Drawing.Point(-20000,-20000);form.Show();
   Call("ManualStart",false);
   Await(Live,"first startup");
   Check(Engine.CapturePacing.Contains("轮询") && AudioApi.Defaults[0]==AudioApi.Source && AudioApi.Defaults[2]=="calls","event rejection fallback and two-role routing");
   Unplug();
   Check(AudioApi.Active==0 && AudioApi.Defaults[0]=="speakers" && !File.Exists(RoutingSnapshot.PathName),"restore before discovery");
   Poll();Check(!Busy && Pending && ((ModernCombo)Get("output")).SelectedItem==null,"unrelated USB digital device left unselected");
   int opens=AudioApi.Opens;AudioApi.Present=3;Poll();Poll();
   Check(!Busy && Pending && (AudioEndpoint)Get("proposedOutput")!=null && ((Control)Get("start")).Text=="确认新端口" && AudioApi.Opens==opens,"unknown hardware port prompts without opening");
   AudioApi.Present=2;AudioApi.RejectEvents=false;AudioApi.SuppressEvents=true;
   Interlocked.Exchange(ref AudioApi.FailActivate,unchecked((int)0x88890004));Poll();Poll();
   Await(()=>!Busy && Engine==null && Pending && ((RecoveryBudget)Get("recoveryBudget")).Count(0)==1,"device invalidated during startup remains recoverable");
   Check(RuntimeConfig.Preferences(root)[5]==AudioApi.Port(1).Id,"failed port never persisted");
   RestoreKnown(2);
   Check(Engine.CaptureWakeTimeouts>=3 && Engine.CapturePacing.Contains("轮询"),"event silence falls back to polling");
   Check(Engine.OutputId==AudioApi.Port(2).Id && RuntimeConfig.Preferences(root)[5]==AudioApi.Port(2).Id &&
     RuntimeConfig.Preferences(root).Take(4).SequenceEqual(new[]{"0","38","1","99"}),"known new port saved and all audio settings preserved");
   AudioApi.Frozen=true;
   Await(()=>Engine==null && !Busy && Pending,"frozen USB clock without driver error is detected",7500);
   AudioApi.Frozen=false;AudioApi.SuppressEvents=false;AudioApi.RejectEvents=true;
   RestoreKnown(1);
   Check((int)Get("successfulRecoveries")==2,"one successful recovery per reconnection");
   AudioApi.Present=0;Interlocked.Exchange(ref AudioApi.FailPadding,unchecked((int)0x80004005));
   Await(()=>!Busy && !Pending && Engine==null,"three attempts exhausted: stop on the next loss before discovery");
   // The fourth automatic restart must be blocked, even if the endpoint returns.
   AudioApi.Present=2;Poll();Poll();
   Check(!Pending && !Busy && Engine==null && AudioApi.Active==0,"restart budget suppresses a rapid failure loop");
   Call("RefreshDevices");Call("ManualStart",false);Await(Live,"manual start clears exhausted budget");
   Unplug();
   AudioApi.Defaults[1]="chosen-headphones";AudioApi.Present=1;Poll();Poll();
   Check(!Pending && !Busy && AudioApi.Defaults[1]=="chosen-headphones" && AudioApi.Active==0,"switch during wait prevents route takeover");
   Call("RefreshDevices");Call("ManualStart",false);Await(Live,"manual resume after user choice");
   Unplug();Call("ManualStop");AudioApi.Present=2;Poll();Poll();
   Check(!Pending && Engine==null && !Busy && AudioApi.Defaults[1]=="chosen-headphones","cancel waiting suppresses restart");
   Call("RefreshDevices");Call("ManualStart",false);Await(Live,"resume and verify manual stop");
   Call("ManualStop");Await(()=>Engine==null && !Busy && !Pending,"normal stop never reconnects");
   Check(AudioApi.Defaults[0]=="speakers" && AudioApi.Defaults[1]=="chosen-headphones" && AudioApi.Defaults[2]=="calls","restore exact per-role selections");
   AudioApi.StartAllowed.Reset();Call("ManualStart",false);
   Await(()=>Busy && AudioApi.WaitingForStart,"start worker held without blocking UI thread");
   Call("ManualStop");AudioApi.StartAllowed.Set();
   Await(()=>!Busy && Engine==null && !Pending && AudioApi.Active==0,"manual stop while opening cancels without restarting");
   Check(AudioApi.Defaults[0]=="speakers" && AudioApi.Defaults[1]=="chosen-headphones","no route change after cancel");
   Call("ManualStart",false);Await(Live,"resume before teardown race");
   AudioApi.ReleaseAllowed.Reset();Interlocked.Exchange(ref AudioApi.FailPadding,unchecked((int)0x80004005));
   Await(()=>Busy && AudioApi.WaitingForRelease,"UI responsive while stop awaits output thread",2800);
   AudioApi.Defaults[0]="changed-during-release";AudioApi.ReleaseAllowed.Set();
   Await(()=>!Busy && Engine==null && !Pending,"output changed during release prevents reconnect");
   Check(AudioApi.Defaults[0]=="changed-during-release" && AudioApi.Defaults[1]=="chosen-headphones","preserve changed role while restoring the other");
   Call("RefreshDevices");Call("ManualStart",false);Await(Live,"start before long release");
   AudioApi.ReleaseAllowed.Reset();Interlocked.Exchange(ref AudioApi.FailPadding,unchecked((int)0x80004005));
   Await(()=>Busy && AudioApi.WaitingForRelease,"wait for slow driver");
   var held=Stopwatch.StartNew();int before=AudioApi.Opens;
   Await(()=>!Busy && Pending && Engine==null,"late driver release handled without abandoning stream");
   Check(held.ElapsedMilliseconds>=3900 && AudioApi.Active==0 && AudioApi.Opens==before,"no replacement until late device is fully released");
   AudioApi.ReleaseAllowed.Set();RestoreKnown(1);
   Call("ManualStop");Await(()=>!Busy && !Pending && Engine==null,"stop after delayed recovery");
   Call("RefreshDevices");Call("ManualStart",true);Await(Live,"channel test fixture running on fake receiver");
   AudioApi.Present=0;Interlocked.Exchange(ref AudioApi.FailPadding,unchecked((int)0x80004005));
   Await(()=>!Busy && Engine==null && !Pending,"failed test does not restart or make sound");
   Check(AudioApi.Unapproved==0 && AudioApi.PeakActive==1 && AudioApi.Active==0 && AudioApi.Packets>10,"no overlapping sessions or unauthorized outputs");
   Check(!File.Exists(RoutingSnapshot.PathName),"no stale route file");
   Teardown();
   Console.WriteLine(new JavaScriptSerializer().Serialize(new{Passed=checks.Count,Checks=checks,Packets=AudioApi.Packets,Opens=AudioApi.Opens,
     PeakActive=AudioApi.PeakActive,Scope="Mock endpoints and route policy, actual bridge, FFmpeg, UI timers, permissions and settings in an isolated folder. No physical output."}));
   return 0;
  }catch(Exception ex){Console.Error.WriteLine(ex);Console.Error.WriteLine("Checks: "+String.Join(", ",checks.ToArray()));return 1;}
  finally{AudioApi.StartAllowed.Set();AudioApi.ReleaseAllowed.Set();Teardown();}
 }
}
