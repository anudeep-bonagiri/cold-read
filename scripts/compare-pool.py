import ctypes,fcntl,os,struct,subprocess,sys,json,re
sys.argv.append("")
def IOWR(n,size): return (3<<30)|(size<<16)|(ord('x')<<8)|n
def module(name):
    fd=os.open("/dev/virtax-storage",os.O_RDONLY); b=bytearray(struct.pack("64sQII",name.encode(),0,0,0)); fcntl.ioctl(fd,IOWR(1,80),b)
    _,size,fail,_=struct.unpack("64sQII",b); assert not fail,name
    cap=1<<18; arr=(ctypes.c_uint64*(2*cap))(); r=bytearray(struct.pack("QQQ",ctypes.addressof(arr),cap,0)); fcntl.ioctl(fd,IOWR(3,24),r)
    n=struct.unpack("QQQ",r)[2]; return fd,[(arr[2*i],arr[2*i+1]) for i in range(n)]
name=sys.argv[1]; pool=open("/var/lib/virtax/pool.img","rb")
# every segment header of the pool that names this layer
size=os.path.getsize("/var/lib/virtax/pool.img"); segs=[]
for at in range(0,size,64<<20):
    pool.seek(at); h=pool.read(4096)
    if h[:4]==b"VXSG":
        ll,=struct.unpack_from("<H",h,40)
        if h[48:48+ll].decode()==name: segs.append((struct.unpack_from("<I",h,8)[0],h[6],at,struct.unpack_from("<QQ",h,16)))
print("segments",sorted(segs))
segs=sorted(segs)
def stream(at,n):
    out=b""
    while n:
        o,w=divmod(at,(64<<20)-4096); k=min(n,(64<<20)-4096-w); pool.seek(segs[o][2]+4096+w); out+=pool.read(k); at+=k; n-=k
    return out
h=stream(0,4096); print(h[:4],[struct.unpack_from("<Q",h,i)[0] for i in (8,16,24,32,40)])
runs=struct.unpack_from("<Q",h,16)[0]; data_at=struct.unpack_from("<Q",h,40)[0]
ix=stream(4096,runs*16); rp=[struct.unpack_from("<QQ",ix,16*i) for i in range(runs)]
fd,rm=module(name); print("runs pool",len(rp),"module",len(rm),"same",sorted(rp)==sorted(rm),"in order",rp==sorted(rp))
pos=data_at; bad=0; first=None; total=0
for f,s in rp:
    a=stream(pos,s); b=b"".join(os.pread(fd,min(1<<20,s-i),f+i) for i in range(0,s,1<<20))
    for i in range(0,s,4096):
        total+=1
        if a[i:i+4096]!=b[i:i+4096]:
            bad+=1; first=first or (hex(f+i),hex(pos+i))
    pos+=s
print("pages",total,"differ",bad,"first",first)
