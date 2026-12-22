#include <sys/resource.h>
#include <sys/wait.h>
#include <unistd.h>
#include <stdlib.h>
#include <stdio.h>
int main(void) {
 struct rusage before={0},after={0},child_usage={0}; int status;
 if(getrusage(RUSAGE_SELF,&before)!=0) return 5;
 pid_t child=fork();
 if(child<0) return 2;
 if(child==0) {
  size_t size=32UL*1024*1024; volatile unsigned char *bytes=malloc(size);
  if(!bytes) _exit(3);
  for(size_t i=0;i<size;i+=4096) bytes[i]=1;
  _exit(0);
 }
 if(wait4(child,&status,0,&child_usage)<0) return 4;
 if(getrusage(RUSAGE_SELF,&after)!=0) return 6;
 printf("{\"root_self_hwm_before\":%ld,\"root_self_hwm_after\":%ld,\"reaped_child_hwm\":%ld,\"child_exit_status\":%d}\n",before.ru_maxrss,after.ru_maxrss,child_usage.ru_maxrss,status);
 return 0;
}
