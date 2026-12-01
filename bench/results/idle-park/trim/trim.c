// Build: gcc -O2 -pthread -o trim trim.c; run: ./trim <heap MiB> (see trim.txt).
// malloc_trim(0) cost on a fragmented glibc heap spread over 4 threads (arenas),
// and the longest malloc/free another thread sees while it runs.
#include <malloc.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
static double now(void){struct timespec t;clock_gettime(CLOCK_MONOTONIC,&t);return t.tv_sec*1e6+t.tv_nsec/1e3;}
#define T 4
static size_t PER; static atomic_int phase=0; static double worst[T];
static void *work(void *a){
  long id=(long)a; size_t n=PER/600; void **p=malloc(n*sizeof(void*)); unsigned s=id+1;
  for(size_t i=0;i<n;i++){p[i]=malloc(64+(rand_r(&s)%1200));((char*)p[i])[0]=1;}
  for(size_t i=0;i<n;i+=2){free(p[i]);p[i]=0;}   // half freed, interleaved: fragmented
  atomic_fetch_add(&phase,1);
  while(atomic_load(&phase)<T+1){}
  if(id==T-1){worst[id]=0;return 0;}
  double w=0; while(atomic_load(&phase)==T+1){double t=now();void*q=malloc(100+(rand_r(&s)%900));free(q);double d=now()-t;if(d>w)w=d;}
  worst[id]=w; return 0;
}
int main(int c,char**v){
  PER=(size_t)atol(v[1])*1024*1024/T; pthread_t th[T];
  for(long i=0;i<T;i++)pthread_create(&th[i],0,work,(void*)i);
  while(atomic_load(&phase)<T){}
  FILE*f=fopen("/proc/self/statm","r");long a,r;fscanf(f,"%ld %ld",&a,&r);fclose(f);
  atomic_store(&phase,T+1); double t=now(); malloc_trim(0); double d=now()-t;
  for(volatile int i=0;i<1000000;i++); atomic_store(&phase,T+2);
  for(int i=0;i<T;i++)pthread_join(th[i],0);
  f=fopen("/proc/self/statm","r");long a2,r2;fscanf(f,"%ld %ld",&a2,&r2);fclose(f);
  double w=0;for(int i=0;i<T;i++)if(worst[i]>w)w=worst[i];
  printf("heap_mib=%s rss_before_mib=%ld rss_after_mib=%ld trim_ms=%.2f worst_other_thread_malloc_us=%.1f\n",v[1],r*4/1024,r2*4/1024,d/1000,w);
  // second trim right after: the cost when there is nothing to give back
  t=now(); malloc_trim(0); printf("second_trim_ms=%.2f\n",(now()-t)/1000);
}
