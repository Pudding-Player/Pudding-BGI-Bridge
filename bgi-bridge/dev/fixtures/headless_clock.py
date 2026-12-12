"""Wake an isolated scheduling worker once under the current Windows login."""
from contextlib import contextmanager
from datetime import datetime
from pathlib import Path
import sys
import time
import uuid


def wake(task_id):
    import ctypes
    from ctypes import wintypes
    target="Local\\PuddingClock-"+str(uuid.UUID(task_id))
    kernel=ctypes.WinDLL("kernel32",use_last_error=True)
    kernel.OpenEventW.argtypes=(wintypes.DWORD,wintypes.BOOL,wintypes.LPCWSTR)
    kernel.OpenEventW.restype=wintypes.HANDLE
    kernel.SetEvent.argtypes=(wintypes.HANDLE,)
    kernel.CloseHandle.argtypes=(wintypes.HANDLE,)
    handle=kernel.OpenEventW(2,False,target)
    if not handle:
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        if not kernel.SetEvent(handle):
            raise ctypes.WinError(ctypes.get_last_error())
    finally:
        kernel.CloseHandle(handle)


@contextmanager
def trigger(due, task_id):
    """The service may reject non-elevated registration. Report which clock actually fired."""
    import pythoncom
    import win32event
    import win32api
    from win32com.client import dynamic
    principal=str(uuid.UUID(task_id))
    name="PuddingClock-"+principal
    program=str(Path(sys.executable).with_name("pythonw.exe"))
    script=Path(__file__).resolve()
    arguments=f'-I -B "{script}" {principal}'
    event=win32event.CreateEvent(None,True,False,"Local\\"+name)
    folder=None
    registered=None
    try:
        try:
            service=dynamic.Dispatch("Schedule.Service")
            service.Connect()
            folder=service.GetFolder("\\")
            definition=service.NewTask(0)
            definition.RegistrationInfo.Description="Pudding isolated one-time clock "+principal
            definition.Principal.LogonType=3
            definition.Principal.RunLevel=0
            definition.Settings.DisallowStartIfOnBatteries=False
            definition.Settings.StopIfGoingOnBatteries=False
            definition.Settings.Hidden=True
            definition.Settings.ExecutionTimeLimit="PT1M"
            clock=definition.Triggers.Create(1)
            clock.StartBoundary=due.astimezone().replace(tzinfo=None).isoformat(timespec="seconds")
            clock.Enabled=True
            action=definition.Actions.Create(0)
            action.Path=program
            action.Arguments=arguments
            action.WorkingDirectory=str(Path.cwd())
            registered=folder.RegisterTaskDefinition(name,definition,2,"","",3)
            report={"source":"Windows Task Scheduler","id":name}
        except (pythoncom.com_error,OSError) as error:
            report={"source":"Windows waitable timer","registrationError":str(error)}
        remaining=max(0,(due-datetime.now(due.tzinfo)).total_seconds())
        if registered is not None:
            if win32event.WaitForSingleObject(event,int(1000*(remaining+26)))!=0:
                report["systemTaskTimeout"]=True
                report["source"]="Windows waitable timer"
        if report["source"]=="Windows waitable timer":
            timer=win32event.CreateWaitableTimer(None,True,None)
            try:
                seconds=max(.05,(due-datetime.now(due.tzinfo)).total_seconds())
                win32event.SetWaitableTimer(timer,-int(seconds*10000000),0,None,None,False)
                if win32event.WaitForSingleObject(timer,int((seconds+5)*1000))!=0:
                    raise TimeoutError("Windows timer did not fire")
            finally:
                win32api.CloseHandle(timer)
        time.sleep(.15)
        report["firedAt"]=datetime.now(due.tzinfo).isoformat()
        yield report
    finally:
        try:
            if registered is not None:
                owned=folder.GetTask(name)
                if owned.Definition.Actions.Item(1).Arguments!=arguments:
                    raise RuntimeError("timer registration ownership changed")
                folder.DeleteTask(name,0)
                try:
                    folder.GetTask(name)
                except pythoncom.com_error as err:
                    code=err.excepinfo[5] if err.excepinfo and err.excepinfo[5] else err.hresult
                    if code & 0xffff not in (2,3):
                        raise
                else:
                    raise RuntimeError("timer registration remains")
                report["removed"]=True
        finally:
            win32api.CloseHandle(event)


if __name__=="__main__":
    wake(sys.argv[1])
