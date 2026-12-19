using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Text.RegularExpressions;

namespace Hd820GameBridge {
 // USB VID/PID and the driver section identify a model, not a unique unit.
 // Only a previously working endpoint of the same model may replace a lost ID.
 internal sealed class ApprovedPorts {
  static readonly StringComparer Eq=StringComparer.OrdinalIgnoreCase;
  static readonly Regex EndpointId=new Regex(@"^\{0\.0\.0\.00000000\}\.\{[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}\}$",RegexOptions.IgnoreCase|RegexOptions.CultureInvariant);
  static readonly Regex FamilyKey=new Regex(@"^USB\\VID_[0-9A-F]{4}&PID_[0-9A-F]{4}&REV_[0-9A-F]{4}(?:&MI_[0-9A-F]{2})?\|[A-Z0-9_.-]{1,80}\|8$",RegexOptions.CultureInvariant);
  const int Limit=32;
  const string Header="HD820-approved-spdif-v1";
  readonly Dictionary<string,string> entries=new Dictionary<string,string>(Eq);
  internal static string Location(string root){return Path.Combine(root,"approved-outputs.txt");}
  internal static string Model(AudioEndpoint device) {
   if(device==null || device.FormFactor!=8 || String.IsNullOrEmpty(device.HardwareKey) || String.IsNullOrEmpty(device.DriverSection))return null;
   string key=(device.HardwareKey+"|"+device.DriverSection+"|8").ToUpperInvariant();
   return key.Length<=160 && FamilyKey.IsMatch(key)?key:null;
  }
  internal bool Remember(AudioEndpoint device){
   if(!RuntimeConfig.IsOutput(device))return false;
   string model=Model(device),existing;
   if(model==null || String.IsNullOrEmpty(device.Id) || !EndpointId.IsMatch(device.Id))return false;
   if(entries.TryGetValue(device.Id,out existing) && Eq.Equals(existing,model))return false;
   if(entries.Count>=Limit && !entries.ContainsKey(device.Id))throw new InvalidDataException("已记住的端口已满，请检查端口记录。");
   entries[device.Id]=model;return true;
  }
  internal string Serialize(){
   return Header+"\r\n"+String.Concat(entries.OrderBy(k=>k.Key,Eq).Select(k=>k.Key+"\t"+k.Value+"\r\n"));
  }
  internal static ApprovedPorts Load(string root){
   var ports=new ApprovedPorts();string file=Location(root);
   if(!File.Exists(file))return ports;
   if(new FileInfo(file).Length>16384)throw new InvalidDataException("端口记录过大。");
   var lines=File.ReadAllLines(file);
   if(lines.Length==0 || lines.Length>Limit+1 || lines[0]!=Header)throw new InvalidDataException("端口记录版本或长度无效。");
   for(int i=1;i<lines.Length;i++){
    var fields=lines[i].Split('\t');
    if(fields.Length!=2 || !EndpointId.IsMatch(fields[0]) || !FamilyKey.IsMatch(fields[1]) || ports.entries.ContainsKey(fields[0]))throw new InvalidDataException("端口记录无效。");
    ports.entries.Add(fields[0],fields[1]);
   }
   return ports;
  }
  internal sealed class Choice {
   internal AudioEndpoint Target,Proposal;
   internal bool Alternate,Ambiguous,Conflict;
  }
  internal Choice Choose(IEnumerable<AudioEndpoint> all,string preferred){
   var decision=new Choice();
   if(String.IsNullOrEmpty(preferred))return decision;
   var outputs=all.Where(RuntimeConfig.IsOutput).ToArray();
   string saved;
   bool registered=entries.TryGetValue(preferred,out saved);
   var exact=outputs.FirstOrDefault(e=>Eq.Equals(e.Id,preferred));
   if(exact!=null){
    // Support pre-3.5 explicit ID preferences, but never bypass a recorded hardware mismatch.
    if(!registered || Eq.Equals(Model(exact),saved))decision.Target=exact;
    else decision.Conflict=true;
    return decision;
   }
   if(!registered)return decision;
   var matching=outputs.Where(e=>Eq.Equals(Model(e),saved)).ToArray();
   if(matching.Length>1){decision.Ambiguous=true;return decision;}
   if(matching.Length==1){
    var match=matching[0];string previouslyUsed;
    if(entries.TryGetValue(match.Id,out previouslyUsed)){
     if(Eq.Equals(previouslyUsed,saved)){decision.Target=match;decision.Alternate=true;}
     else decision.Conflict=true;
    }else decision.Proposal=match;
   }
   return decision;
  }
  internal static bool Same(AudioEndpoint left,AudioEndpoint right){
   return left!=null && right!=null && !String.IsNullOrEmpty(left.Id) && Eq.Equals(left.Id,right.Id)
     && left.FormFactor==right.FormFactor && Eq.Equals(left.HardwareKey,right.HardwareKey)
     && Eq.Equals(left.DriverSection,right.DriverSection) && Eq.Equals(left.Interface,right.Interface);
  }
 }

 internal enum LinkIssue { None, Device, CaptureClock, OutputStalled, EncoderStalled, SustainedLoss, Encoder, Fatal }
 internal static class AudioFault {
  internal static LinkIssue Classify(Exception error,bool live){
   if(error==null || error is OperationCanceledException)return LinkIssue.Fatal;
   if(error is COMException){
    switch(unchecked((uint)error.HResult)){
     case 0x88890004: // AUDCLNT_E_DEVICE_INVALIDATED
     case 0x88890026: // AUDCLNT_E_RESOURCES_INVALIDATED
     case 0x88890010: // Audio service not running
     case 0x8889000A: // exclusive endpoint still occupied
     case 0x80070490: // endpoint not found
     case 0x8007048F: // device not connected
     case 0x80010108: // RPC_E_DISCONNECTED
     case 0x800706BA: // RPC_S_SERVER_UNAVAILABLE
     case 0x80004005: // driver returned E_FAIL while reading padding
      return LinkIssue.Device;
    }
   }
   if(live && error is TimeoutException)return LinkIssue.CaptureClock;
   return LinkIssue.Fatal;
  }
  internal static bool Retryable(LinkIssue issue){return issue!=LinkIssue.Fatal && issue!=LinkIssue.None;}
 }

 // Count actual restarts, not discovery polls. Never loop when a driver or codec keeps failing.
 internal sealed class RecoveryBudget {
  readonly Queue<long> attempts=new Queue<long>();
  internal const int Maximum=3;
  internal const long WindowMs=120000;
  internal void Clear(){attempts.Clear();}
  internal int Count(long now){while(attempts.Count>0 && now-attempts.Peek()>=WindowMs)attempts.Dequeue();return attempts.Count;}
  internal bool TrySpend(long now){if(Count(now)>=Maximum)return false;attempts.Enqueue(now);return true;}
  internal int Delay(long now){return new int[]{1000,2500,6000,12000}[Count(now)];}
 }

 // A deliberate switch to other headphones must survive a delayed reconnect.
 internal sealed class RouteGuard {
  internal readonly string Console,Media;
  internal RouteGuard(string console,string media){Console=console;Media=media;}
  internal static RouteGuard Read(){return new RouteGuard(AudioApi.DefaultId(0),AudioApi.DefaultId(1));}
  internal bool Matches(RouteGuard other){
   return other!=null && !String.IsNullOrWhiteSpace(Console) && !String.IsNullOrWhiteSpace(Media)
    && String.Equals(Console,other.Console,StringComparison.OrdinalIgnoreCase)
    && String.Equals(Media,other.Media,StringComparison.OrdinalIgnoreCase);
  }
 }
}
