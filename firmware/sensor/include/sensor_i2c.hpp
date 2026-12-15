#pragma once
#include "sensor_common.hpp"
#include "driver/gpio.h"
#include "driver/i2c.h"
#include "esp_rom_sys.h"
#include <cstdio>
#include <cstring>

namespace sensor {
constexpr auto I2C_SDA = GPIO_NUM_6, I2C_SCL = GPIO_NUM_7;

inline void release_i2c_pins() {
  for (auto pin : {I2C_SDA, I2C_SCL}) {
    gpio_reset_pin(pin);
    gpio_set_pull_mode(pin, GPIO_FLOATING);
  }
}

// Release open-drain lines and clock a stuck slave out of a partial transfer.
inline bool recover_i2c(bool pullup = false, const CancelCheck *check = nullptr) {
  if (cancelled(check)) return false;
  constexpr auto sda = I2C_SDA, scl = I2C_SCL;
  struct ReleasePins { ~ReleasePins() { release_i2c_pins(); } } release;
  for (auto pin : {sda, scl}) {
    gpio_reset_pin(pin); // Restore GPIO mux after the peripheral releases it.
    gpio_set_level(pin, 1);
    gpio_set_direction(pin, GPIO_MODE_INPUT_OUTPUT_OD);
    gpio_set_pull_mode(pin, pullup ? GPIO_PULLUP_ONLY : GPIO_FLOATING);
  }
  // Long cables and weak external pull-ups need time to charge after the
  // mux switch; sampling immediately can report a false stuck bus.
  esp_rom_delay_us(50);
  auto high = [check](gpio_num_t pin) {
    for (int i = 0; i < 100; ++i) {
      if (cancelled(check)) return false;
      if (gpio_get_level(pin)) return true;
      esp_rom_delay_us(10);
    }
    return false;
  };
  printf("I2C: idle SDA(GPIO6)=%d SCL(GPIO7)=%d internal_pullup=%d\n",
         gpio_get_level(sda), gpio_get_level(scl), int(pullup));
  if (!high(scl)) return false;
  if (cancelled(check)) return false;
  // A slow rising edge on a long SDA line must not be mistaken for a slave
  // holding SDA low. Give it ~200 us before starting recovery pulses.
  auto settle_sda = [check, sda]() {
    for (int i = 0; i < 20; ++i) {
      if (cancelled(check)) return false;
      if (gpio_get_level(sda)) return true;
      esp_rom_delay_us(10);
    }
    return false;
  };
  if (gpio_get_level(sda) || settle_sda()) return true; // Idle bus needs no pulses.
  if (cancelled(check)) return false;
  // ~20 kHz (25 us half-period): slow enough for weak pull-ups and long
  // lines, 16 clocks release a stuck 16-bit frame and its ACK reliably.
  for (int i = 0; i < 16 && !gpio_get_level(sda); ++i) {
    if (cancelled(check)) return false;
    gpio_set_level(scl, 0); esp_rom_delay_us(25);
    gpio_set_level(scl, 1);
    if (!high(scl)) return false;
    esp_rom_delay_us(25);
  }
  if (cancelled(check)) return false;
  // Generate a proper STOP (SDA goes high while SCL stays high).
  gpio_set_level(scl, 0); gpio_set_level(sda, 0); esp_rom_delay_us(25);
  gpio_set_level(scl, 1);
  if (!high(scl)) { gpio_set_level(sda, 1); return false; }
  esp_rom_delay_us(25); gpio_set_level(sda, 1); esp_rom_delay_us(25);
  return high(sda);
}
inline bool is_i2c(const char *type) {
  if (!type) return false;
  return !strcmp(type,"sht4x") || !strcmp(type,"sht3x") || !strcmp(type,"aht20") ||
         !strcmp(type,"bme280") || !strcmp(type,"bmp280");
}
struct I2C {
  bool ready = false;
  esp_err_t last_status = ESP_OK;
  bool active() const { return !cancelled(check); }
  bool wait(unsigned ms) const { return wait_sensor_ms(ms, check); }

  // ESP32-C3 / ESP-IDF 5.3.1 stores the timeout as a 5-bit exponent:
  // 2^tout core-clock cycles (I2C_TIME_OUT_REG_V == 0x1F). The ESP32-style
  // 0xFFFFF would be rejected with ESP_ERR_INVALID_ARG on this target.
#ifdef I2C_LL_MAX_TIMEOUT
  static constexpr int stretch_timeout = I2C_LL_MAX_TIMEOUT < 23 ? I2C_LL_MAX_TIMEOUT : 23;
#else
  static constexpr int stretch_timeout = 23; // 2^23 cycles @ 80 MHz ~= 105 ms.
#endif

  // ESP-IDF 5.3.1's esp_driver_i2c can spin on BUS_BUSY before applying
  // its timeout. The legacy hardware driver resets the FSM and bounds
  // the RTOS wait in i2c_master_cmd_begin(). This bus has a single owner.
  // skip_recovery is used by the retry loop, which has just recovered the
  // bus explicitly and must not repeat the same GPIO sequence.
  explicit I2C(uint32_t hz = 100000, bool pullup = false, const CancelCheck *cancel = nullptr,
               bool skip_recovery = false)
      : check(cancel) {
    if (!active()) return;
    // Sample the physical bus with GPIO inputs enabled, before the legacy
    // peripheral claims the pins. gpio_get_level is not a reliable idle
    // check when the GPIO input path is disabled by a peripheral mux.
    if (!skip_recovery && !recover_i2c(pullup, check)) {
      last_status = ESP_ERR_TIMEOUT;
      puts("I2C: pre-init bus recovery failed");
      return;
    }
    pins_configured = true;
    i2c_config_t c{};
    c.mode = I2C_MODE_MASTER;
    c.sda_io_num = I2C_SDA;
    c.scl_io_num = I2C_SCL;
    c.sda_pullup_en = pullup;
    c.scl_pullup_en = pullup;
    c.master.clk_speed = hz;
    last_status = i2c_param_config(I2C_NUM_0, &c);
    if (last_status == ESP_OK)
      last_status = i2c_driver_install(I2C_NUM_0, I2C_MODE_MASTER, 0, 0, 0);
    ready = last_status == ESP_OK;
    if (ready) {
      // Glitch filter (~7 APB clocks) suppresses spikes picked up by long
      // sensor leads. A rejection here only reduces margin, never the bus.
      const auto filter_status = i2c_filter_enable(I2C_NUM_0, 7);
      if (filter_status != ESP_OK)
        printf("I2C: filter_enable(7) warning: %d\n", int(filter_status));
      const auto timeout_status = i2c_set_timeout(I2C_NUM_0, stretch_timeout);
      if (timeout_status != ESP_OK)
        printf("I2C: set_timeout(%d) warning: %d\n", stretch_timeout, int(timeout_status));
    }
  }
  I2C(const I2C &) = delete;
  I2C &operator=(const I2C &) = delete;
  ~I2C() {
    if (ready) i2c_driver_delete(I2C_NUM_0);
    if (pins_configured) release_i2c_pins();
  }
  bool probe(uint8_t a) {
    if (!can_transfer()) return false;
    alignas(void *) uint8_t storage[I2C_LINK_RECOMMENDED_SIZE(1)]{};
    auto command = i2c_cmd_link_create_static(storage, sizeof storage);
    if (!command) return transfer_result(ESP_ERR_NO_MEM);
    auto status = i2c_master_start(command);
    if (status == ESP_OK) status = i2c_master_write_byte(command, a << 1, true);
    if (status == ESP_OK) status = i2c_master_stop(command);
    if (status == ESP_OK) status = i2c_master_cmd_begin(I2C_NUM_0, command, transfer_ticks);
    i2c_cmd_link_delete_static(command);
    if (status != ESP_OK && status != ESP_FAIL)
      printf("I2C: probe address=0x%02x status=%d\n", unsigned(a), int(status));
    return transfer_result(status);
  }
  bool write(uint8_t a, const uint8_t *b, size_t n) {
    return can_transfer() &&
        transfer_result(i2c_master_write_to_device(I2C_NUM_0, a, b, n, transfer_ticks));
  }
  bool read(uint8_t a, uint8_t *b, size_t n) {
    return can_transfer() &&
        transfer_result(i2c_master_read_from_device(I2C_NUM_0, a, b, n, transfer_ticks));
  }
  bool reg(uint8_t a, uint8_t reg, uint8_t *b, size_t n) {
    return can_transfer() &&
        transfer_result(i2c_master_write_read_device(I2C_NUM_0, a, &reg, 1, b, n, transfer_ticks));
  }

private:
  static constexpr auto transfer_ticks = pdMS_TO_TICKS(40) + 1;
  const CancelCheck *check;
  bool pins_configured = false;

  bool can_transfer() {
    // The bounded hardware transaction detects a stuck bus after muxing.
    return ready && active() && last_status != ESP_ERR_TIMEOUT;
  }
  bool transfer_result(esp_err_t status) {
    last_status = status == ESP_FAIL ? ESP_ERR_NOT_FOUND : status;
    return last_status == ESP_OK;
  }
};
template<class Cancel>
inline void scan_i2c(Cancel cancelled) {
  if (cancelled()) return;
  const CancelCheck check = cancelled;
  if (!recover_i2c(true, &check)) { puts("I2C scan: bus held low or cancelled"); return; }
  I2C bus(50000, true, &check);
  if (!bus.ready) { printf("I2C scan: init error=%d\n", bus.last_status); return; }
  unsigned found = 0;
  for (unsigned a = 8; a <= 0x77 && !cancelled(); ++a) {
    if (bus.probe(a)) { printf("I2C scan: ACK 0x%02x\n", a); ++found; }
    else if (bus.last_status != ESP_ERR_NOT_FOUND) {
      if (!cancelled()) printf("I2C scan: error=%d at 0x%02x\n", bus.last_status, a);
      break;
    }
  }
  printf("I2C scan: %u address(es) found\n", found);
}
} // namespace sensor
