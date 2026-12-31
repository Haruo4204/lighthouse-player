import ctypes,sys
from ctypes import wintypes as w
u=ctypes.windll.user32;V=ctypes.c_void_p;ctypes.windll.shcore.SetProcessDpiAwareness(2)
class MI(ctypes.Structure):_fields_=[("size",w.DWORD),("mon",w.RECT),("work",w.RECT),("flags",w.DWORD)]
screens=[]
@ctypes.WINFUNCTYPE(ctypes.c_bool,V,V,V,V)
def mon(h,a,b,c):
    i=MI();i.size=ctypes.sizeof(MI);u.GetMonitorInfoW(V(h),ctypes.byref(i));screens.append((i.flags&1,i.work.left,i.work.top,i.work.right,i.work.bottom));return True
u.EnumDisplayMonitors(None,None,mon,0)
other=[s for s in screens if not s[0]]
if len(sys.argv)<2:print(screens);sys.exit()
# The other screen; off every screen if there is none. Never activated, never raised.
x,y=(other[0][1]+40,other[0][2]+40) if other else (-6000,0)
pid=int(sys.argv[1]);u.SetWindowPos.argtypes=[V,V]+[ctypes.c_int]*4+[ctypes.c_uint];u.GetWindowTextLengthW.argtypes=[V]
@ctypes.WINFUNCTYPE(ctypes.c_bool,V,V)
def cb(h,_):
    p=w.DWORD();u.GetWindowThreadProcessId(V(h),ctypes.byref(p))
    if p.value==pid and u.IsWindowVisible(V(h)) and u.GetWindowTextLengthW(V(h)):u.SetWindowPos(V(h),None,x,y,0,0,0x15)
    return True
u.EnumWindows(cb,0)
