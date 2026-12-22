#include "sleep_heartbeat.hpp"
#include <cassert>
#include <iostream>
using namespace sensor::heartbeat;
static Plan plan_for(uint32_t total, uint32_t mode, uint64_t alarm) {
  Plan p{0,total,mode,0,0}; p.check=seal(p);
  assert(initialize(p,alarm,8<<19)); // synthetic 125 kHz slow-clock
  return p;
}
int main() {
  assert(enabled(31,30) && !enabled(30,30) && !enabled(29,30));
  assert(!enabled(100,0) && !enabled(100,7) && !enabled(604801,10));
  assert(effective({4,30},4)==30 && effective({4,30},5)==0);
  assert(!effective({4,9},4) && !effective({},1));
  Setting setting{}; unsigned writes=0;
  auto save=[&](const Setting&){++writes; return true;};
  assert(stage(setting,1,0,save) && writes==0); // legacy config needs no write
  assert(stage(setting,4,30,save) && stage(setting,4,30,save) && writes==1);
  assert(!stage(setting,5,10,[](const Setting&){return false;}) && effective(setting,4)==30);
  assert(stage(setting,5,10,save) && effective(setting,4)==0 && effective(setting,5)==10);
  assert(stage(setting,0,0,save) && effective(setting,5)==0); // re-provision/rebind
  for(auto mode : {10u,30u}) for (auto total : {1800u,1801u,86400u,604800u}) {
    const uint64_t start=mask-125000*(mode-1); // counter wraps on first alarm
    const uint64_t first=(start+125000*mode)&mask;
    auto p=plan_for(total,mode,first);
    auto alarm=first;
    const auto actual_end=(start+uint64_t(125000)*total)&mask;
    assert(p.deadline==actual_end);
    unsigned pulses=0, boots=0;
    for(unsigned i=0;i<=total/mode+1;i++){
      auto d=step(p,true,(alarm+830)&mask,alarm); // variable startup/pulse time is NOT added
      if(d.boot) { ++boots; assert(alarm==actual_end); break; }
      pulses+=d.pulse;
      alarm=d.alarm;
    }
    assert(pulses==(total-1)/mode && boots==1);
    auto early=step(p,true,(first-1000)&mask,first);
    assert(!early.boot && !early.pulse && early.alarm==first);
    assert(step(p,false,first,first).boot); // charge/combined/unknown wake
    auto late=step(p,true,(actual_end+5000)&mask,first);
    assert(late.boot && !late.pulse);
    auto near=step(p,true,(actual_end-100)&mask, (actual_end-100)&mask);
    assert(!near.boot && !near.pulse && near.alarm==actual_end);
    auto missed=step(p,true,(first+3*p.period_ticks)&mask,first);
    assert(!missed.boot && distance((first+3*p.period_ticks)&mask,missed.alarm)==p.period_ticks);
    p.deadline^=1ULL<<40; assert(step(p,true,first,first).boot);
    p.deadline^=1ULL<<40; p.mode_s=3; assert(step(p,true,first,first).boot);
  }
  auto p=plan_for(1800,30,1234); assert(!initialize(p,1234,0));
  assert(!initialize(p,1234,1) && !initialize(p,1234,UINT32_MAX));
  std::cout<<"Sleep LED: both periods, seven-day deadlines, rollover, invalid, early, late and real wakes OK\n";
}
