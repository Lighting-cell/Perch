"""Runs inside a dedicated Windows Terminal tab. No external packages."""
import ctypes, json, os, pathlib, subprocess, sys, time, traceback
P=pathlib.Path
clock=time.perf_counter
def put(n,obj):
    p=P(n+'.tmp')
    p.write_text(json.dumps(obj), encoding='utf8')
    p.replace(n+'.json')

def worker():
    ready=clock()
    k=ctypes.windll.kernel32
    h=k.GetStdHandle(-11)
    mode=ctypes.c_ulong()
    assert k.GetConsoleMode(h,ctypes.byref(mode))
    assert k.SetConsoleMode(h,mode.value|5)
    k.SetConsoleOutputCP(65001)
    time.sleep(.55)
    plain='2026-12-16 12:00:00 INFO build=perch '+('abcd'*10)+'\r\n'
    styled='\x1b[32mOK\x1b[0m \x1b[36mbuild process\x1b[0m '+('0123456789'*5)+'\r\n'
    wide='终端压力测试 数据完整性检查 '+('中文字符'*4)+' end\r\n'
    cases={'ascii':plain*20000,'ansi':styled*20000,'cjk':wide*20000,
           'redraw':''.join('\r\x1b[2KProgress %06d '%i+'#'*52 for i in range(30000)),
           'long':'1234567890'*20000,'pulse':'heartbeat','warm':plain*200}
    deadline=clock()+105
    plan=json.loads(P("plan.json").read_text())
    put("worker",dict(pid=os.getpid(),size=list(os.get_terminal_size()),at=clock(),ready=ready))
    for i,kind in enumerate(plan):
        while not P("go%d"%i).exists():
            if P("stop").exists() or clock()>deadline: return
            time.sleep(.01)
        data=plain*100 if kind=='steady' else cases[kind]
        count=len(data.encode('utf8'))*(3000 if kind=='steady' else 1)
        start=clock()
        # The same Unicode console output API and write size on both paths.
        if kind=='steady':
            for tick in range(3000):
                delay=start+tick/100-clock()
                if delay>0:time.sleep(delay)
                sys.stdout.write(data)
                sys.stdout.flush()
        else:
            for j in range(0,len(data),8192):
                sys.stdout.write(data[j:j+8192])
        sys.stdout.write('\r\nZPEND%04dQ\r\n'%i)
        sys.stdout.flush()
        end=clock()
        put('w%d'%i,dict(kind=kind,n=i,start=start,end=end,bytes=count,size=list(os.get_terminal_size())))
    while not P('stop').exists() and clock()<deadline:time.sleep(.02)

def host(mode):
    root=P.cwd()
    home=root/'home'
    db=home/'Perch'
    db.mkdir(parents=True,exist_ok=True)
    os.environ.update(USERNAME='PerchBench'+root.name,LOCALAPPDATA=str(home),APPDATA=str(home),
                      USERPROFILE=str(home),PERCH_CONFIG=str(home/'config.toml'))
    os.environ.pop("DEEPSEEK_API_KEY",None)
    os.environ.pop("PERCH_DISABLE_CHAT",None)
    if mode=="nochat":os.environ["PERCH_DISABLE_CHAT"]="1"
    (home/'config.toml').write_text("update_check=false\nnotify_flash=false\nnotify_waiting=false\nscrollback_lines=10000\n")
    cmd='""'+sys.executable+'" -S payload.py worker & exit"'
    if mode=='wt':
        args=[os.environ["COMSPEC"],"/D","/K",cmd]
    else:
        spec=dict(shell="cmd",command=cmd,cwd=str(root),chat_id=1)
        (db/'sessions.json').write_text(json.dumps(dict(sessions=[spec],recent_cwds=[])))
        args=[str(root/'perch.exe')]
    # cmd /K accepts an unquoted executable path in the synthetic workspace.
    if ' ' not in sys.executable:
        cmd=sys.executable+' -S payload.py worker & exit'
        if mode=='wt':args=[os.environ["COMSPEC"],"/D","/K",cmd]
        else:
            spec['command']=cmd
            (db/'sessions.json').write_text(json.dumps(dict(sessions=[spec],recent_cwds=[])))
    start=clock()
    child=subprocess.Popen(args)
    put("host",dict(pid=os.getpid(),child=child.pid,at=start,size=list(os.get_terminal_size())))
    while child.poll() is None and not P('stop').exists() and clock()-start<112:
        time.sleep(.05)
    if child.poll() is None:
        try: child.wait(timeout=.6)
        except subprocess.TimeoutExpired:
            child.terminate()
            child.wait(timeout=4)

if __name__=='__main__':
    if sys.argv[1]=='host':os.chdir(sys.argv[2])
    try:
        worker() if sys.argv[1]=='worker' else host(sys.argv[3])
    except Exception:
        P(sys.argv[1]+'.err').write_text(traceback.format_exc())
