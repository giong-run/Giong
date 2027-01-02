// delayproxy <listen port> <target port> <one-way delay us>: 127.0.0.1 TCP proxy that
// delivers every chunk <delay> after it arrived (stands in for netem, not in this kernel).
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>
typedef struct N{struct N*n;double due;int len,off;char b[];}N;
static double now(void){struct timespec t;clock_gettime(CLOCK_MONOTONIC,&t);return t.tv_sec*1e6+t.tv_nsec/1e3;}
int main(int c,char**v){int one=1;double d=atof(v[3]);signal(SIGCHLD,SIG_IGN);prctl(PR_SET_TIMERSLACK,1000);
 int l=socket(AF_INET,SOCK_STREAM,0);setsockopt(l,SOL_SOCKET,SO_REUSEADDR,&one,4);struct sockaddr_in a={.sin_family=AF_INET,.sin_port=htons(atoi(v[1])),.sin_addr.s_addr=htonl(INADDR_LOOPBACK)};
 if(bind(l,(void*)&a,sizeof a)||listen(l,8)){perror("bind");return 1;}
 for(;;){int s[2];s[0]=accept(l,0,0);if(s[0]<0)continue;if(fork()){close(s[0]);continue;}
  close(l);prctl(PR_SET_PDEATHSIG,SIGKILL);s[1]=socket(AF_INET,SOCK_STREAM,0);a.sin_port=htons(atoi(v[2]));if(connect(s[1],(void*)&a,sizeof a))return 1;
  setsockopt(s[0],IPPROTO_TCP,TCP_NODELAY,&one,4);setsockopt(s[1],IPPROTO_TCP,TCP_NODELAY,&one,4);
  N*h[2]={0},*t[2]={0};// h[i]: chunks read from s[i], for s[1-i]
  for(;;){double n=now(),w=1e6;for(int i=0;i<2;i++){while(h[i]&&h[i]->due<=n){N*q=h[i];ssize_t r=write(s[1-i],q->b,q->len);if(r!=q->len)return 0;h[i]=q->n;if(!h[i])t[i]=0;free(q);}if(h[i]&&h[i]->due-n<w)w=h[i]->due-n;}
   struct pollfd p[2]={{s[0],POLLIN,0},{s[1],POLLIN,0}};struct timespec ts={0,w>=1e6?999999999:(long)(w*1000)};ppoll(p,2,&ts,0);
   for(int i=0;i<2;i++)if(p[i].revents){N*q=malloc(sizeof(N)+65536);q->len=read(s[i],q->b,65536);if(q->len<=0)return 0;q->due=now()+d;q->n=0;if(t[i])t[i]->n=q;else h[i]=q;t[i]=q;}
  }}}
