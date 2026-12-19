using System;
using System.Threading;

namespace Hd820GameBridge {
 // The output owns its scratch block. The reader reuses its own block only
 // after the copy into the bounded queue has completed. No WASAPI calls in lock.
 internal sealed class EncodedQueue {
  readonly byte[][] storage=new byte[8][];
  int start,count;
  internal EncodedQueue(){for(int i=0;i<storage.Length;i++)storage[i]=new byte[RealtimeAc3Encoder.BurstBytes];}
  internal int Count {get{lock(storage)return count;}}
  internal int Push(byte[] burst,bool fps){
   if(burst==null || burst.Length!=RealtimeAc3Encoder.BurstBytes)throw new ArgumentException("An AC3 burst must be complete.");
   int limit=fps?4:8;
   lock(storage){
    int skipped=Math.Max(0,count-limit+1);
    start=(start+skipped)%storage.Length;count-=skipped;
    Buffer.BlockCopy(burst,0,storage[(start+count)%storage.Length],0,burst.Length);count++;
    return skipped;
   }
  }
  internal bool TryTake(byte[] destination){
   if(destination==null || destination.Length!=RealtimeAc3Encoder.BurstBytes)throw new ArgumentException("Incorrect AC3 scratch block size.");
   lock(storage){
    if(count==0)return false;
    Buffer.BlockCopy(storage[start],0,destination,0,destination.Length);
    start=(start+1)%storage.Length;count--;return true;
   }
  }
  internal void Clear(){lock(storage){start=count=0;}}
 }

 // No change to the PCM clock target. During scheduling jitter, move more
 // already encoded audio into the hardware buffer before the next late wake.
 internal sealed class OutputReserve {
  internal const uint NormalFrames=960,ProtectedFrames=1920;
  internal const long ProtectMs=12000;
  long until;
  internal long Activations;
  internal volatile uint Threshold=NormalFrames;
  internal uint Update(long now,long gap,uint padding,uint capacity,bool fps,bool playing){
   uint room=capacity<1536?0:capacity-1536;
   if(!fps || !playing){until=0;return Threshold=fps?Math.Min(room,NormalFrames):room;}
   if(gap>=14 || padding<=384){
    if(now>=until)Interlocked.Increment(ref Activations);
    until=now+ProtectMs;
   }
   return Threshold=Math.Min(room,now<until?ProtectedFrames:NormalFrames);
  }
 }

 internal struct PipelineSample {
  internal long Ms,Captured,Encoded,Rendered,Dropped,Underruns,SkippedInput;
  internal PipelineSample(long ms,long captured,long encoded,long rendered,long dropped,long underruns,long skippedInput){
   Ms=ms;Captured=captured;Encoded=encoded;Rendered=rendered;Dropped=dropped;Underruns=underruns;SkippedInput=skippedInput;
  }
 }
 // Read from the UI's low-rate timer. Never take a lock on a worker to detect
 // a stuck COM call. Ignore one-off gaps and a single late sample after sleep.
 internal sealed class ProgressWatch {
  internal const long NoProgressMs=2400;
  internal const long WindowMs=6000;
  PipelineSample previous,window;
  long outputSince,encoderSince,captureSince;
  bool initialized;
  int impaired;
  internal int BadWindows {get{return impaired;}}
  internal void Reset(){initialized=false;impaired=0;}
  internal LinkIssue Observe(PipelineSample s){
   if(!initialized || s.Ms<previous.Ms || s.Ms-previous.Ms>3000 ||
      s.Captured<previous.Captured || s.Encoded<previous.Encoded || s.Rendered<previous.Rendered ||
      s.Dropped<previous.Dropped || s.Underruns<previous.Underruns || s.SkippedInput<previous.SkippedInput){
    initialized=true;previous=window=s;outputSince=encoderSince=captureSince=s.Ms;impaired=0;return LinkIssue.None;
   }
   if(s.Rendered!=previous.Rendered)outputSince=s.Ms;
   if(s.Encoded!=previous.Encoded)encoderSince=s.Ms;
   if(s.Captured!=previous.Captured)captureSince=s.Ms;
   previous=s;
   if(s.Ms-outputSince>=NoProgressMs)return LinkIssue.OutputStalled;
   if(s.Ms-captureSince>=3400)return LinkIssue.CaptureClock;
   if(s.Ms-encoderSince>=NoProgressMs && s.Ms-captureSince<800 && s.Captured>0)return LinkIssue.EncoderStalled;
   if(s.Ms-window.Ms>=WindowMs){
    long produced=s.Encoded-window.Encoded,delivered=s.Rendered-window.Rendered,pcm=s.Captured-window.Captured;
    long lost=s.Dropped-window.Dropped,empty=s.Underruns-window.Underruns,skipped=s.SkippedInput-window.SkippedInput;
    bool degraded=(produced>=90 && lost>=10 && lost>=produced*.08)
               || (delivered>=90 && empty>=12 && empty>=delivered*.12)
               || (pcm>=144000 && skipped>=pcm*.12);
    window=s;impaired=degraded?impaired+1:0;
    if(impaired>=2)return LinkIssue.SustainedLoss;
   }
   return LinkIssue.None;
  }
  internal static string Description(LinkIssue issue){
   switch(issue){
    case LinkIssue.OutputStalled:return "数字输出持续无进展";
    case LinkIssue.EncoderStalled:return "采集正常，但 AC3 编码停滞";
    case LinkIssue.CaptureClock:return "虚拟入口时钟停滞";
    case LinkIssue.SustainedLoss:return "连续两个观察窗口出现大量丢包或欠载";
    default:return "音频链路需要重新连接";
   }
  }
 }
}
