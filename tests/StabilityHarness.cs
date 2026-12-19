using System;
using System.IO;
using System.Linq;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Threading;
using System.Web.Script.Serialization;
using Hd820GameBridge;

internal static class StabilityHarness {
 static readonly List<string> checks=new List<string>();
 static void Check(bool ok,string name){if(!ok)throw new Exception(name);checks.Add(name);}
 static AudioEndpoint Device(int n){
  return new AudioEndpoint{Id="{0.0.0.00000000}.{00000000-0000-4000-8000-"+n.ToString("D12")+"}",State=1,
   Interface="USB PnP Sound Device",Name="数字输出",FormFactor=8,
   HardwareKey=@"USB\VID_0D8C&PID_000C&REV_0100&MI_00",DriverSection="USB108X64"};
 }
 static void Ports(){
  var first=Device(1);var next=Device(2);var unknown=Device(3);var other=Device(4);other.HardwareKey=@"USB\VID_0DB0&PID_DA75&REV_0005&MI_00";
  var ports=new ApprovedPorts();
  Check(ports.Choose(new[]{next},null).Target==null,"no implicit first-use authorization");
  Check(ports.Choose(new[]{next},first.Id).Target==null,"no alias before model enrollment");
  Check(ports.Choose(new[]{first},first.Id).Target==first,"compatible with existing exact ID");
  Check(ports.Remember(first) && ports.Remember(next) && !ports.Remember(next),"enroll only once");
  string root=Path.Combine(AppDomain.CurrentDomain.BaseDirectory,"port-store");
  Directory.CreateDirectory(root);RuntimeConfig.AtomicWrite(ApprovedPorts.Location(root),ports.Serialize());
  ports=ApprovedPorts.Load(root);
  first.State=4;
  var alt=ports.Choose(new[]{first,next,other},first.Id);
  Check(alt.Target==next && alt.Alternate,"inactive original and one known equivalent");
  next.State=2;
  Check(ports.Choose(new[]{first,next,other},first.Id).Target==null,"disabled alternative and unrelated Realtek cannot substitute");
  next.State=1;
  var suggestion=ports.Choose(new[]{unknown,other},first.Id);
  Check(suggestion.Proposal==unknown && suggestion.Target==null,"new port needs explicit confirmation");
  var ambiguous=ports.Choose(new[]{next,unknown},first.Id);
  Check(ambiguous.Target==null && ambiguous.Ambiguous,"multiple model matches fail closed");
  first.State=1;
  Check(ports.Choose(new[]{first,next,unknown},first.Id).Target==first,"exact saved port wins");
  next.FormFactor=1;
  Check(!RuntimeConfig.IsOutput(next) && !ports.Remember(next) && ports.Choose(new[]{next},first.Id).Target==null,"speaker spoofing digital name excluded");
  next.FormFactor=8;next.DriverSection="OtherDriver";
  Check(ports.Choose(new[]{next},next.Id).Conflict && ports.Choose(new[]{next},first.Id).Target==null,"driver change fails closed");
  next.DriverSection="USB108X64";next.Name="扬声器";
  Check(!RuntimeConfig.IsOutput(next),"non-digital endpoint excluded");
  next.Name="数字输出";next.HardwareKey=null;
  Check(ports.Choose(new[]{next},next.Id).Target==null && !ApprovedPorts.Same(next,Device(2)),"lost identity requires manual check");
  var corrupted=ports.Serialize()+"not valid\r\n";RuntimeConfig.AtomicWrite(ApprovedPorts.Location(root),corrupted);
  bool rejected=false;try{ApprovedPorts.Load(root);}catch(InvalidDataException){rejected=true;}
  Check(rejected && File.ReadAllText(ApprovedPorts.Location(root))==corrupted,"malformed port history not partially imported");
  var guard=new RouteGuard("game","media");
  Check(guard.Matches(new RouteGuard("Game","MEDIA")) && !guard.Matches(new RouteGuard("headphones","media")) &&
        !guard.Matches(new RouteGuard("game","other")) && !guard.Matches(null),"respect both user-selected route roles");
  foreach(uint hr in new uint[]{0x80004005,0x88890004,0x88890026,0x8889000a,0x80070490,0x88890010})
   Check(AudioFault.Classify(new COMException("localized",unchecked((int)hr)),false)==LinkIssue.Device,"retry HRESULT "+hr.ToString("X8"));
  foreach(uint hr in new uint[]{0x88890008,0x80070005,0x80070057})
   Check(!AudioFault.Retryable(AudioFault.Classify(new COMException("",unchecked((int)hr)),false)),"do not retry HRESULT "+hr.ToString("X8"));
  Check(!AudioFault.Retryable(AudioFault.Classify(new OperationCanceledException(),true)),"manual cancellation stays stopped");
  var budget=new RecoveryBudget();
  Check(budget.TrySpend(0) && budget.TrySpend(1900) && budget.TrySpend(4000) && !budget.TrySpend(119999),"limit reconnect attempts");
  Check(budget.TrySpend(120000) && !budget.TrySpend(120001),"rolling window, no retry stampede");
  budget.Clear();Check(budget.Count(120002)==0,"explicit user restart clears budget");
 }

 static LinkIssue Replay(int seconds,Func<int,PipelineSample> frame){
  var watch=new ProgressWatch();
  for(int t=0;t<=seconds*1000;t+=400){var issue=watch.Observe(frame(t));if(issue!=LinkIssue.None)return issue;}
  return LinkIssue.None;
 }
 static void Watch(){
  Check(Replay(3600,t=>new PipelineSample(t,48L*t,t/32,t/32+2,t/100000,0,0))==LinkIssue.None,"hour healthy with rare skips, no restart");
  Check(Replay(4,t=>new PipelineSample(t,48*t,t/32,10,t/32,0,0))==LinkIssue.OutputStalled,"output halted while encoding continues");
  Check(Replay(4,t=>new PipelineSample(t,48*t,0,t/32,0,t/32,0))==LinkIssue.EncoderStalled,"encoder halted while capture continues");
  Check(Replay(5,t=>new PipelineSample(t,0,0,t/32,0,0,0))==LinkIssue.CaptureClock,"virtual capture stalls");
  Check(Replay(15,t=>new PipelineSample(t,48*t,t/32,t/32-(long)(t/32*.131),(long)(t/32*.131),0,0))==LinkIssue.SustainedLoss,"13.1 percent sustained drop scenario");
  Check(Replay(30,t=>new PipelineSample(t,48*t,t/32,t/32,t<3400?0:30,0,0))==LinkIssue.None,"isolated burst of loss does not reboot");
  Check(Replay(15,t=>new PipelineSample(t,48*t,t/32,t/32,0,t/200,0))==LinkIssue.SustainedLoss,"sustained silence replacement");
  Check(Replay(15,t=>new PipelineSample(t,48*t,t/32,t/32,0,0,8*t))==LinkIssue.SustainedLoss,"sustained PCM loss");
  var w=new ProgressWatch();w.Observe(new PipelineSample(0,0,0,0,0,0,0));
  Check(w.Observe(new PipelineSample(60000,0,0,0,0,0,0))==LinkIssue.None,"ignore system pause without observations");
  Check(w.Observe(new PipelineSample(50,0,0,0,0,0,0))==LinkIssue.None,"new engine resets observation");
 }

 static void QueueTests(){
  var queue=new EncodedQueue();var input=new byte[6144];var dest=new byte[6144];
  for(int i=0;i<8;i++){input[0]=(byte)i;input[6143]=(byte)(i+10);if(queue.Push(input,false)!=0)throw new Exception("unexpected overflow");}
  input[0]=8;input[6143]=18;
  Check(queue.Push(input,true)==5 && queue.Count==4,"mode switch removes exactly five stale whole bursts");
  input[0]=255;
  for(int i=5;i<=8;i++){
   Check(queue.TryTake(dest) && dest[0]==i && dest[6143]==i+10,"borrowed buffer copied and ordered "+i);
  }
  Check(!queue.TryTake(dest) && queue.Count==0,"drained queue empty");
  bool invalid=false;try{queue.Push(new byte[6143],true);}catch(ArgumentException){invalid=true;}
  Check(invalid,"incomplete burst rejected");
  int drops=0,received=0,mostRecent=0;Exception problem=null;
  var producer=new Thread(delegate(){
   try{for(int i=1;i<=50000;i++){
    Buffer.BlockCopy(BitConverter.GetBytes(i),0,input,0,4);Buffer.BlockCopy(input,0,input,6140,4);
    drops+=queue.Push(input,(i/100)%2==0);
    if((i&63)==0)Thread.Yield();
   }}catch(Exception e){problem=e;}
  });
  producer.Start();
  while(producer.IsAlive || queue.Count!=0){
   if(!queue.TryTake(dest)){Thread.Yield();continue;}
   int current=BitConverter.ToInt32(dest,0);
   if(current<=mostRecent || current!=BitConverter.ToInt32(dest,6140))throw new Exception("overwritten or reordered block");
   received++;mostRecent=current;
  }
  producer.Join();
  Check(problem==null && mostRecent==50000 && drops+received==50000 && received>0,"50000 concurrent writes accounted for, no torn frames");
  queue.Clear();
 }
 // Model the observed 3840-frame hardware with 2ms polls. A producer
 // supplies an already encoded FIFO. Only the poll schedule varies.
 static int Simulate(bool adaptive,int stall){
  int empties=0;
  for(int phase=0;phase<32;phase+=2){
   var reserve=new OutputReserve();
   int queued=2,previous=0,available=0;
   uint padding=1536;
   for(int t=2;t<30000;){
    int elapsed=t-previous;previous=t;
    uint consumption=(uint)elapsed*48;
    if(padding>0 && consumption>=padding)empties++;
    padding=consumption>=padding?0:padding-consumption;
    int now=(t+phase)/32;queued=Math.Min(4,queued+now-available);available=now;
    uint threshold=adaptive?reserve.Update(t,elapsed,padding,3840,true,true):960u;
    if(padding<=threshold && queued>0){padding+=1536;queued--;}
    if(padding>3840)throw new Exception("driver capacity exceeded");
    t+=stall==0?2:(t+phase)%256==0?stall:2;
   }
  }
  return empties;
 }
 static void Reserve(){
  var r=new OutputReserve();
  Check(r.Update(1,2,1152,3840,true,true)==960,"unchanged healthy trigger");
  Check(r.Update(25,24,600,3840,true,true)==1920,"scheduling gap temporarily protects output");
  Check(r.Update(80,2,600,1920,true,true)==384,"cannot exceed usable device capacity");
  Check(r.Update(12026,2,600,3840,true,true)==960 && r.Activations==1,"normal trigger returns after quiet period");
  Check(r.Update(12030,2,96,3840,true,true)==1920,"low-water guard catches near exhaustion");
  Check(r.Update(12040,2,0,3840,false,true)==2304,"standard mode stays unchanged");
  Check(r.Update(12060,2,0,3840,true,false)==960,"startup silence cannot trigger protection");
 }
 public static void Main(){
  Ports();Watch();Reserve();QueueTests();
  var traces=new List<object>();
  foreach(int ms in new[]{0,12,16,20,24,28,32,36,40,48,64}){
   int old=Simulate(false,ms),current=Simulate(true,ms);
   Check(current<=old && (ms!=0 || current==0),"no more empty events for "+ms+"ms wake gap");
   traces.Add(new{GapMs=ms,Fixed=old,Adaptive=current});
  }
  Check(Simulate(true,30)<Simulate(false,30),"protect against repeated 30ms stalls");
  Console.WriteLine(new JavaScriptSerializer().Serialize(new{Passed=checks.Count,Checks=checks,Simulations=traces,Scope="Deterministic scheduling model only, not an acoustic test. 16 phases x 30 seconds each; 2ms nominal polling and periodic gaps."}));
 }
}
