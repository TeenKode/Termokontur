// Board: Termokontur c3-sht40-v1, ESP32-C3 SuperMini (discrete active-low GPIO8 LED).
#include "sleep_heartbeat.hpp"
#include "esp_attr.h"
#include "esp_sleep.h"
#include "esp_wake_stub.h"
#include "esp_rom_gpio.h"
#include "esp_rom_sys.h"
#include "hal/clk_tree_ll.h"
#include "hal/rtc_cntl_ll.h"
#include "soc/gpio_reg.h"
#include "soc/gpio_sig_map.h"
#include "soc/io_mux_reg.h"
#include "soc/rtc.h"
#include "soc/rtc_cntl_reg.h"

#if !CONFIG_IDF_TARGET_ESP32C3
#error "Review LED pin, sleep controller and timer for this target"
#endif
namespace {
namespace hb=sensor::heartbeat;
RTC_DATA_ATTR constinit hb::Plan plan{};
// If a retained plan or calibration fails validation, don't repeatedly full
// boot every 10 s. Suppress the optional feature until the next cold reset.
RTC_DATA_ATTR constinit uint32_t inhibited=0;
constexpr uint32_t LED=8, CHARGE=4;
// IDF pins GPIO4's input and pull-up with gpio_hold_en when arming the
// low-level charger wake. Read the pad; never release/reconfigure its hold.
static inline __attribute__((always_inline)) bool charger_wake() {
  return rtc_cntl_ll_gpio_get_wakeup_status() || !(REG_READ(GPIO_IN_REG)&BIT(CHARGE));
}
void RTC_IRAM_ATTR heartbeat_stub() {
  esp_default_wake_deep_sleep();
  if (esp_wake_stub_get_wakeup_cause()!=RTC_TIMER_TRIG_EN ||
      rtc_cntl_ll_gpio_get_wakeup_status()) return;
  if (!hb::valid(plan)) { inhibited=1; return; }
  const uint64_t alarm=(uint64_t(REG_GET_FIELD(RTC_CNTL_SLP_TIMER1_REG,RTC_CNTL_SLP_VAL_HI))<<32)
                       | REG_READ(RTC_CNTL_SLP_TIMER0_REG);
  if (!plan.period_ticks && !hb::initialize(plan,alarm,clk_ll_rtc_slow_load_cal())) {
    inhibited=1; return;
  }
  const auto d=hb::step(plan,true,rtc_cntl_ll_get_rtc_time(),alarm);
  if (d.boot) return;
  // If the digital input is not readable/high after a pure timer wake, do
  // not full-boot at every slice. Skip this cycle of pulses; the unmodified
  // RTC GPIO source can wake normally and the original deadline still wins.
  const bool pad_high=!charger_wake();
  if (d.pulse && pad_high) {
    // No global pad hold/unhold: GPIO4's charger wake configuration stays intact.
    // Set the off latch before enabling output. GPIO8 is never held across reset.
    REG_WRITE(GPIO_OUT_W1TS_REG,BIT(LED));
    esp_rom_gpio_pad_select_gpio(LED);
    esp_rom_gpio_connect_out_signal(LED,SIG_GPIO_OUT_IDX,false,false);
    REG_CLR_BIT(IO_MUX_GPIO8_REG,FUN_PD|FUN_PU|FUN_IE|SLP_SEL);
    REG_WRITE(GPIO_ENABLE_W1TS_REG,BIT(LED));
    REG_WRITE(GPIO_OUT_W1TC_REG,BIT(LED));
    for (unsigned ms=0;ms<25 && !charger_wake();++ms) esp_rom_delay_us(1000);
    REG_WRITE(GPIO_OUT_W1TS_REG,BIT(LED));
    REG_WRITE(GPIO_ENABLE_W1TC_REG,BIT(LED)); // high impedance, no pulls
  }
  if (rtc_cntl_ll_gpio_get_wakeup_status() || (pad_high && charger_wake())) return;
  // If a long wake latency consumed the real deadline, fall through rather
  // than program an alarm in the past and sleep for an entire counter wrap.
  const auto now=rtc_cntl_ll_get_rtc_time();
  const auto to_work=hb::distance(now,plan.deadline);
  if (to_work<=uint64_t(plan.period_ticks>>12) || to_work>=hb::half) return;
  auto next=pad_high ? d.alarm : plan.deadline;
  const auto left=hb::distance(now,next);
  if (left<=uint64_t(plan.period_ticks>>12) || left>=hb::half) {
    next=to_work<plan.period_ticks ? plan.deadline : (now+plan.period_ticks)&hb::mask;
  }
  rtc_cntl_ll_set_wakeup_timer(next);
  esp_wake_stub_sleep(&heartbeat_stub);
}
}
// Call only from the normal application, immediately before deep sleep.
void configure_sleep_led(uint32_t seconds, uint32_t mode) {
  if (!inhibited && sensor::heartbeat::enabled(seconds,mode) &&
      esp_sleep_enable_timer_wakeup(uint64_t(mode)*1000000)==ESP_OK) {
    plan={0,seconds,mode,0,0};
    plan.check=sensor::heartbeat::seal(plan);
    esp_set_deep_sleep_wake_stub(&heartbeat_stub);
  } else {
    plan={};
    esp_set_deep_sleep_wake_stub(&esp_default_wake_deep_sleep);
  }
}
