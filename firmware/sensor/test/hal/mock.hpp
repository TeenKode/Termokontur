#pragma once
#include <cstdint>
#include <cstring>
#include <map>
#include <vector>
using gpio_num_t = int;
constexpr int GPIO_NUM_5=5, GPIO_NUM_6=6, GPIO_NUM_7=7;
constexpr int GPIO_MODE_INPUT_OUTPUT_OD=1, GPIO_FLOATING=0, GPIO_PULLUP_ONLY=1;
using esp_err_t = int;
constexpr int I2C_NUM_0=0, I2C_MODE_MASTER=0;
constexpr int ESP_OK=0, ESP_FAIL=-1, ESP_ERR_NO_MEM=257, ESP_ERR_TIMEOUT=263, ESP_ERR_NOT_FOUND=261, ESP_ERR_INVALID_ARG=258;
using portMUX_TYPE = int;
#define portMUX_INITIALIZER_UNLOCKED 0
#define portENTER_CRITICAL(p) ((void)(p))
#define portEXIT_CRITICAL(p) ((void)(p))
#define pdMS_TO_TICKS(ms) (ms)
struct i2c_config_t {
  int mode=0, sda_io_num=0, scl_io_num=0, sda_pullup_en=0, scl_pullup_en=0;
  struct { uint32_t clk_speed=0; } master;
};
#define I2C_LINK_RECOMMENDED_SIZE(n) ((n) + 1)
namespace mock {
inline std::map<int,std::vector<uint8_t>> samples;
inline std::map<std::pair<int,int>,std::vector<uint8_t>> registers;
inline std::vector<std::vector<uint8_t>> writes;
inline int fail_reads = 0;
inline bool fail_bus_init = false, fail_bus_install = false;
inline int timeout_address = -1;
inline unsigned probe_timeouts = 0;
inline std::vector<int> probes;
inline std::vector<unsigned> timeouts;
inline unsigned delay_ticks = 0;
inline unsigned transactions = 0;
inline std::vector<uint32_t> speeds;
inline std::vector<bool> pullups;
inline int stuck_pin = -1;
inline int live_bus = 0;
inline bool peripheral_gpio_reads_zero = false;
inline std::map<int,int> pin_pull_mode;
inline std::vector<int> gpio_resets;
inline std::vector<int> set_timeouts;
inline std::vector<int> filters;
inline std::vector<int> reg_reads;
inline unsigned reads = 0;
inline int sda_release_after_scl_pulses = 0;
inline int fail_set_timeout = ESP_OK, fail_filter_enable = ESP_OK;
inline int reg_timeouts = 0;
inline int nack_reads = 0;
inline std::vector<uint8_t> nack_write_once;
inline void clear() {
  samples.clear(); registers.clear(); writes.clear(); speeds.clear(); pullups.clear();
  pin_pull_mode.clear(); timeouts.clear(); probes.clear(); gpio_resets.clear();
  set_timeouts.clear(); filters.clear(); reg_reads.clear(); nack_write_once.clear();
  fail_reads = 0; fail_bus_init = false; fail_bus_install = false; probe_timeouts = 0;
  timeout_address = -1; stuck_pin = -1; delay_ticks = 0; transactions = 0;
  peripheral_gpio_reads_zero = false;
  fail_set_timeout = ESP_OK; fail_filter_enable = ESP_OK;
  reg_timeouts = 0; nack_reads = 0; reads = 0; sda_release_after_scl_pulses = 0;
}
inline int copy(const std::vector<uint8_t> &data,uint8_t *out,size_t n) {
  if (data.size()<n) return -1;
  memcpy(out,data.data(),n); return ESP_OK;
}
}
inline int i2c_param_config(int,const i2c_config_t *c) {
  if (mock::fail_bus_init) return ESP_ERR_TIMEOUT;
  mock::pullups.push_back(c->sda_pullup_en);
  mock::speeds.push_back(c->master.clk_speed);
  mock::pin_pull_mode[c->sda_io_num] = c->sda_pullup_en;
  mock::pin_pull_mode[c->scl_io_num] = c->scl_pullup_en;
  return ESP_OK;
}
inline int i2c_driver_install(int,int,size_t,size_t,int) {
  if (mock::fail_bus_install) return ESP_ERR_NO_MEM;
  ++mock::live_bus;
  return ESP_OK;
}
inline int i2c_driver_delete(int) { --mock::live_bus; return ESP_OK; }
inline int i2c_set_timeout(int,int tout) {
  mock::set_timeouts.push_back(tout);
  return mock::fail_set_timeout;
}
inline int i2c_filter_enable(int,int threshold) {
  mock::filters.push_back(threshold);
  return mock::fail_filter_enable;
}
inline uint8_t *i2c_cmd_link_create_static(uint8_t *storage,unsigned) { return storage; }
inline void i2c_cmd_link_delete_static(uint8_t *) {}
inline int i2c_master_start(uint8_t *) { return ESP_OK; }
inline int i2c_master_stop(uint8_t *) { return ESP_OK; }
inline int i2c_master_write_byte(uint8_t *command,uint8_t byte,bool) { *command=byte; return ESP_OK; }
inline int i2c_master_cmd_begin(int,uint8_t *command,unsigned ticks) {
  const int a = *command >> 1;
  mock::timeouts.push_back(ticks);
  mock::probes.push_back(a);
  if (mock::probe_timeouts) { --mock::probe_timeouts; return ESP_ERR_TIMEOUT; }
  if (a == mock::timeout_address) return ESP_ERR_TIMEOUT;
  return mock::samples.count(a) || mock::registers.count({a,0xd0}) ? ESP_OK : ESP_FAIL;
}
inline int i2c_master_write_to_device(int,uint8_t a,const uint8_t *b,size_t n,unsigned ticks) {
  mock::timeouts.push_back(ticks);
  ++mock::transactions;
  mock::writes.emplace_back(b,b+n);
  if (!mock::nack_write_once.empty() &&
      mock::nack_write_once == std::vector<uint8_t>(b,b+n)) {
    mock::nack_write_once.clear();
    return ESP_FAIL;
  }
  return mock::samples.count(a) || mock::registers.count({a,0xd0}) ? ESP_OK : ESP_FAIL;
}
inline int i2c_master_read_from_device(int,uint8_t a,uint8_t *b,size_t n,unsigned ticks) {
  mock::timeouts.push_back(ticks);
  ++mock::transactions;
  ++mock::reads;
  if (mock::fail_reads > 0) { --mock::fail_reads; return ESP_ERR_TIMEOUT; }
  if (mock::nack_reads > 0) { --mock::nack_reads; return ESP_FAIL; }
  return mock::copy(mock::samples[a],b,n);
}
inline int i2c_master_write_read_device(int,uint8_t a,const uint8_t *reg,size_t,uint8_t *b,size_t n,unsigned ticks) {
  mock::timeouts.push_back(ticks);
  mock::reg_reads.push_back(a * 256 + *reg);
  if (mock::reg_timeouts > 0) { --mock::reg_timeouts; return ESP_ERR_TIMEOUT; }
  return mock::copy(mock::registers[{a,*reg}],b,n);
}
inline void vTaskDelay(unsigned ticks) { mock::delay_ticks += ticks; }
inline void esp_rom_delay_us(unsigned) {}
inline int64_t esp_timer_get_time() { static int64_t t=0; return ++t; }
inline int gpio_set_level(int pin,int level) {
  // Simulate a slave releasing SDA after a few slow recovery clocks.
  if (pin == GPIO_NUM_7 && level == 1 && mock::sda_release_after_scl_pulses > 0 &&
      --mock::sda_release_after_scl_pulses == 0) mock::stuck_pin = -1;
  return ESP_OK;
}
inline int gpio_set_direction(int,int) { return ESP_OK; }
inline int gpio_set_pull_mode(int pin,int mode) { mock::pin_pull_mode[pin] = mode; return ESP_OK; }
inline int gpio_reset_pin(int pin) { mock::gpio_resets.push_back(pin); return ESP_OK; }
inline int gpio_get_level(int pin) { return pin == mock::stuck_pin || (mock::live_bus && mock::peripheral_gpio_reads_zero) ? 0 : 1; }
