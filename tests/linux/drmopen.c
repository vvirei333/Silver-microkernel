/* Minimal probe: the exact open/ioctl sequence libseat uses. */
static long sys6(long n,long a,long b,long c,long d,long e,long f){register long x8 __asm__("x8")=n;register long x0 __asm__("x0")=a;register long x1 __asm__("x1")=b;register long x2 __asm__("x2")=c;register long x3 __asm__("x3")=d;register long x4 __asm__("x4")=e;register long x5 __asm__("x5")=f;__asm__ volatile("svc #0":"+r"(x0):"r"(x8),"r"(x1),"r"(x2),"r"(x3),"r"(x4),"r"(x5):"memory");return x0;}
static long sys3(long n,long a,long b,long c){return sys6(n,a,b,c,0,0,0);}
static void put(const char*s,unsigned n){sys3(64,1,(long)s,n);}
static void num(const char*l,long v){char d[24];int c=0;unsigned long u=v<0?(unsigned long)-v:(unsigned long)v;do{d[c++]='0'+u%10;u/=10;}while(u);unsigned ll=0;while(l[ll])ll++;put(l,ll);char o[24];int i=0;while(c)o[i++]=d[--c];o[i++]='\n';sys3(64,1,(long)o,i);}
void _start(void){
 long fd=sys3(56,-100,(long)"/dev/dri/card0",0x802); num("open card O_NONBLOCK: ",fd);
 if(fd<0) fd=sys3(56,-100,(long)"/dev/dri/card0",2); num("open card blocking: ",fd);
 long tty=sys3(56,-100,(long)"/dev/tty0",0x802); num("open tty0 O_NONBLOCK: ",tty);
 long v=0; if(tty>=0){long r=sys3(29,tty,0x5600,(long)&v);num("VT_OPENQRY: ",r);num("  vt: ",v);
  r=sys3(29,tty,0x5606,1);num("VT_ACTIVATE 1: ",r);
  r=sys3(29,tty,0x5607,1);num("VT_WAITACTIVE 1: ",r);
  r=sys3(29,tty,0x5603,(long)&v);num("VT_GETSTATE: ",r);num("  active: ",v&0xffff);}
 sys3(93,0,0,0); for(;;){}
};