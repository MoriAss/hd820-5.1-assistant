using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using Microsoft.Win32;

namespace Hd820GameBridge {
 internal static class AudioApi {
  public static void Check(int hr,string action){if(hr<0)throw new COMException(action+"失败（0x"+unchecked((uint)hr).ToString("X8")+"）",hr);}
  public static void Release(object obj){if(obj!=null && Marshal.IsComObject(obj))Marshal.ReleaseComObject(obj);}
  public static T Activate<T>(IMMDevice d){Guid g=typeof(T).GUID;object o;Check(d.Activate(ref g,1,IntPtr.Zero,out o),"打开音频接口");return (T)o;}
  public static T Service<T>(IAudioClient a){Guid g=typeof(T).GUID;object o;Check(a.GetService(ref g,out o),"打开音频缓冲接口");return (T)o;}
  public static string DefaultId(int role){var e=(IMMEnumerator)new MMEnumerator();IMMDevice d=null;try{Check(e.GetDefaultAudioEndpoint(0,role,out d),"读取默认音频设备");string id;d.GetId(out id);return id;}finally{Release(d);Release(e);}}
  public static IMMDevice Device(string id){var e=(IMMEnumerator)new MMEnumerator();try{IMMDevice d;Check(e.GetDevice(id,out d),"找到音频设备");return d;}finally{Release(e);}}
  public static List<AudioEndpoint> Endpoints(){return Enumerate(false);}
  internal static List<AudioEndpoint> ForSelection(){return Enumerate(true);}
  static List<AudioEndpoint> Enumerate(bool selectionOnly){
   var list=new List<AudioEndpoint>();var e=(IMMEnumerator)new MMEnumerator();IMMCollection c=null;var defaults=new string[2];
   for(int role=0;role<2;role++){IMMDevice d=null;try{if(e.GetDefaultAudioEndpoint(0,role,out d)==0)d.GetId(out defaults[role]);}finally{Release(d);}}
   try{Check(e.EnumAudioEndpoints(0,15,out c),"枚举音频设备");uint n;c.GetCount(out n);for(uint i=0;i<n;i++){
    IMMDevice d=null;IAudioClient a=null;
    try{if(c.Item(i,out d)<0 || d==null)continue;var ep=new AudioEndpoint();if(d.GetId(out ep.Id)<0 || String.IsNullOrEmpty(ep.Id) || d.GetState(out ep.State)<0)continue;ep.DefaultConsole=ep.Id==defaults[0];ep.DefaultMultimedia=ep.Id==defaults[1];
     string guid=ep.Id.Substring(ep.Id.LastIndexOf('.')+1);
     using(var key=Registry.LocalMachine.OpenSubKey(@"SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Render\"+guid+@"\Properties")){
      ep.Name=key==null?ep.Id:Convert.ToString(key.GetValue("{a45c254e-df1c-4efd-8020-67d146a850e0},2",ep.Id));ep.Interface=key==null?"":Convert.ToString(key.GetValue("{b3f8fa53-0004-438e-9003-51a46e139bfc},6",""));
      if(key!=null){
       ep.HardwareKey=Convert.ToString(key.GetValue("{80f111c3-b103-42e1-afb6-db7a6fa8be1f},0",""));
       ep.DriverSection=Convert.ToString(key.GetValue("{a8b865dd-2e3d-4094-ad97-e593a70c75d6},6",""));
       object type=key.GetValue("{1da5d803-d492-4edd-8c23-e0c0ffee7f0e},0",null);
       if(type is int)ep.FormFactor=(int)type;
      }
     }
     if(ep.State==1 && (!selectionOnly || (ep.Interface??"").IndexOf("Voicemeeter",StringComparison.OrdinalIgnoreCase)>=0)){
      try{a=Activate<IAudioClient>(d);IntPtr p;Check(a.GetMixFormat(out p),"读取音频格式");try{ep.Mix=AudioFormat.Read(p);}finally{Marshal.FreeCoTaskMem(p);}}catch(COMException){}catch(InvalidOperationException){}
     }
     list.Add(ep);
    }catch(System.IO.IOException){}catch(COMException){}catch(UnauthorizedAccessException){}finally{Release(a);Release(d);}
   }}finally{Release(c);Release(e);}return list;
  }
 }
}
