static long sys6(long n,long a,long b,long c,long d,long e,long f){register long x8 __asm__("x8")=n;register long x0 __asm__("x0")=a;register long x1 __asm__("x1")=b;register long x2 __asm__("x2")=c;register long x3 __asm__("x3")=d;register long x4 __asm__("x4")=e;register long x5 __asm__("x5")=f;__asm__ volatile("svc #0":"+r"(x0):"r"(x8),"r"(x1),"r"(x2),"r"(x3),"r"(x4),"r"(x5):"memory");return x0;}
void _start(void){
 static char *argv[]={(char*)"sh",(char*)"/sfs/sbin/boot-session-debug2",0};
 static char *envp[]={(char*)"PATH=/sfs/bin:/sfs/usr/bin:/sfs/sbin:/sfs/usr/sbin",(char*)"HOME=/tmp",(char*)"XDG_CONFIG_HOME=/tmp/.config",(char*)"XDG_RUNTIME_DIR=/tmp",(char*)"TERM=linux",0};
 sys6(221,(long)"/sfs/bin/sh",(long)argv,(long)envp,0,0,0);
 sys6(93,127,0,0,0,0,0); for(;;){}
};