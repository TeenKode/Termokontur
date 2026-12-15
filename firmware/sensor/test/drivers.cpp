#include "sensor_drivers.hpp"
#include <algorithm>
#include <cassert>
#include <iostream>

int main() {
  using namespace sensor;
  uint8_t reference[] = {0xbe, 0xef};
  assert(crc8(reference, 2) == 0x92); // Sensirion datasheet CRC example.
  uint8_t scratch[] = {0x50,0x05,0x4b,0x46,0x7f,0xff,0x0c,0x10};
  assert(dallas_crc(scratch, 8) == 0x1c); // DS18B20 power-on scratchpad.
  for (auto name : {"sht4x","sht3x","aht20","bme280","bmp280","dht11","dht22","ds18b20"}) {
    mock::clear(); Record r{};
    assert(supported(name));
    assert(!read_sensor(name, r));
    assert(r.error == 2); // Disconnected lines never turn into successful zeros.
  }
  assert(supported("bmp280"));
  // HAL allocation failures and probe timeout must not leak handles or
  // produce a successful sample. Retry can use a newly initialized bus.
  {
    mock::clear();
    mock::samples[0x44] = {0xbe,0xef,0x92,0xbe,0xef,0x92};
    Record r{};
    int io = ESP_OK;
    mock::fail_bus_init = true;
    assert(!read_sensor("sht4x", r, &io) && io == ESP_ERR_TIMEOUT);
    assert(mock::live_bus == 0 && mock::transactions == 0);
    mock::fail_bus_init = false;
    mock::fail_bus_install = true;
    assert(!read_sensor("sht4x", r, &io) && io == ESP_ERR_NO_MEM);
    assert(mock::live_bus == 0 && mock::transactions == 0);
    mock::fail_bus_install = false;
    mock::timeout_address = 0x44;
    assert(!read_sensor("sht4x", r, &io) && io == ESP_ERR_TIMEOUT);
    assert(mock::live_bus == 0 && mock::transactions == 0);
    mock::timeout_address = -1;
    assert(read_sensor("sht4x", r, &io) && io == ESP_OK && r.error == 0);
    assert(mock::live_bus == 0);
  }
  // A GPIO input path may read zero while the peripheral owns the mux.
  // It must not prevent actual hardware transactions after a valid idle check.
  {
    mock::clear();
    mock::peripheral_gpio_reads_zero = true;
    mock::samples[0x44] = {0xbe,0xef,0x92,0xbe,0xef,0x92};
    Record sample{};
    int io = ESP_OK;
    assert(read_sensor("sht4x", sample, &io));
    assert(sample.error == 0 && io == ESP_OK && mock::transactions == 2);
    assert(mock::live_bus == 0);
  }
  // Reproduce the logged failure sequence: probe timeout, bus release,
  // a new driver at 50 kHz, then a successful command on the same address.
  {
    mock::clear();
    mock::samples[0x44] = {0xbe,0xef,0x92,0xbe,0xef,0x92};
    mock::probe_timeouts = 1;
    Record sample{};
    unsigned count = 0;
    assert(read_sensor_retry("sht4x", sample, [] { return false; }, &count));
    assert(count == 2 && sample.error == 0 && mock::live_bus == 0);
    assert((mock::probes == std::vector<int>{0x44, 0x44}));
    assert((mock::speeds == std::vector<uint32_t>{100000, 50000}));
    assert(std::all_of(mock::timeouts.begin(), mock::timeouts.end(),
                       [](unsigned ticks) { return ticks > 0 && ticks <= 50; }));
    assert(mock::pin_pull_mode[GPIO_NUM_6] == GPIO_FLOATING);
    assert(mock::pin_pull_mode[GPIO_NUM_7] == GPIO_FLOATING);
    for (const auto pin : {GPIO_NUM_6, GPIO_NUM_7}) {
      mock::clear();
      mock::stuck_pin = pin;
      assert(read_sensor_retry("sht4x", sample, [] { return false; }, &count));
      assert(count == 3 && sample.error == 2 && mock::probes.empty());
      assert(mock::live_bus == 0 && mock::pin_pull_mode[pin] == GPIO_FLOATING);
    }
  }
  assert(!supported(nullptr) && !is_i2c(nullptr));
  {
    mock::clear();
    const CancelCheck cancel = [] { return true; };
    assert(!recover_i2c(true, &cancel));
    I2C bus(100000, false, &cancel);
    assert(!bus.ready && !bus.probe(0x44));
    assert(mock::live_bus == 0);
  }
  // Cancellation during conversion must prevent any subsequent I2C read
  // or retry; DHT's two-second startup wait must also terminate promptly.
  {
    mock::clear();
    mock::samples[0x44] = {0xbe,0xef,0x92,0xbe,0xef,0x92};
    Record cancelled_sample{};
    unsigned count = 0;
    assert(!read_sensor_retry("sht4x", cancelled_sample,
        [] { return mock::delay_ticks >= 20; }, &count));
    assert(count == 1 && mock::transactions == 1);
    assert(mock::live_bus == 0);
    mock::clear();
    assert(!read_sensor_retry("dht22", cancelled_sample,
        [] { return mock::delay_ticks >= 60; }, &count));
    assert(count == 1 && mock::delay_ticks == 60);
    mock::clear();
    cancelled_sample.temperature = 12345;
    cancelled_sample.humidity = 56789;
    assert(!read_sensor("unknown", cancelled_sample));
    assert(cancelled_sample.error == 2 && cancelled_sample.temperature == 0 &&
           cancelled_sample.humidity == NO_HUMIDITY && mock::live_bus == 0);
    assert(!read_sensor(nullptr, cancelled_sample));
  }
  for (auto name : {"sht3x","sht4x"}) {
    mock::clear();
    int address = !strcmp(name,"sht3x") ? 0x45 : 0x46;
    mock::samples[address] = {0xbe,0xef,0x92,0xbe,0xef,0x92};
    Record r{};
    assert(read_sensor(name,r));
    assert(r.error == 0 && r.temperature > 85500 && r.temperature < 85600);
    assert(r.humidity > 74000 && r.humidity < 88000);
    assert(mock::writes.back()[0] == (!strcmp(name,"sht3x") ? 0x24 : 0xfd));
    mock::samples[address][2] ^= 1;
    assert(!read_sensor(name,r) && r.error == 1);
  }
  mock::clear();
  mock::samples[0x44] = {0xbe,0xef,0x92,0xbe,0xef,0x92};
  mock::fail_reads = 1;
  Record retry{};
  unsigned attempts = 0;
  assert(read_sensor_retry("sht4x", retry, [] { return false; }, &attempts));
  assert(retry.error == 0 && attempts == 2);
  assert(mock::speeds.front() == 100000 && mock::speeds.back() == 50000);
  assert((mock::pullups == std::vector<bool>{true, true})); // Internal pull-ups from attempt 1.
  assert(std::all_of(mock::filters.begin(), mock::filters.end(),
                     [](int f) { return f == 7; }));
  assert(std::all_of(mock::set_timeouts.begin(), mock::set_timeouts.end(),
                     [](int t) { return t == I2C::stretch_timeout; }));
  assert(mock::writes[mock::writes.size()-2] == std::vector<uint8_t>({0x94}));
  assert(mock::live_bus == 0);
  mock::stuck_pin = GPIO_NUM_7; assert(!recover_i2c(true));
  mock::stuck_pin = GPIO_NUM_6; assert(!recover_i2c(true));
  mock::stuck_pin = -1; assert(recover_i2c(true));
  scan_i2c([] { return false; });
  assert(mock::live_bus == 0);
  mock::clear();
  assert(read_sensor_retry("sht4x", retry, [] { return false; }, &attempts));
  assert(retry.error == 2 && attempts == 3);
  assert((mock::speeds == std::vector<uint32_t>{100000, 50000, 25000}));
  assert(mock::pullups.size() == 3 &&
         std::all_of(mock::pullups.begin(), mock::pullups.end(), [](bool p) { return p; }));
  assert(!read_sensor_retry("sht4x", retry, [] { return true; }, &attempts));
  assert(attempts == 0);
  mock::clear();
  // AHT20 calibrated, not busy, both 20-bit ADCs at half-scale.
  std::vector<uint8_t> aht = {0x08,0x80,0,0x08,0,0};
  aht.push_back(crc8(aht.data(),aht.size()));
  mock::samples[0x38] = aht;
  Record r{};
  assert(read_sensor("aht20",r));
  assert(r.temperature == 50000 && r.humidity == 50000);
  mock::samples[0x38].back() ^= 1;
  assert(!read_sensor("aht20",r) && r.error == 1);
  mock::samples[0x38][0] = 0x88;
  assert(!read_sensor("aht20",r) && r.error == 2);
  mock::clear();
  mock::registers[{0x77,0xd0}] = {0x60};
  mock::registers[{0x77,0xf3}] = {0};
  // Bosch datasheet temperature reference: T1=27504,T2=26435,T3=-1000;
  // ADC_T=519888 -> 25.08 degrees C.
  std::vector<uint8_t> cal(26);
  auto le = [](auto &b,int pos,int v) { b[pos]=v&255; b[pos+1]=(v>>8)&255; };
  le(cal,0,27504); le(cal,2,26435); le(cal,4,-1000); cal[25]=75;
  mock::registers[{0x77,0x88}] = cal;
  mock::registers[{0x77,0xe1}] = {0x6a,0x01,0,0x14,0x25,0x03,0x1e};
  mock::registers[{0x77,0xf7}] = {0x80,0,0,0x7e,0xed,0,0x7e,0x01};
  assert(read_sensor("bme280",r));
  assert(r.temperature >= 25080 && r.temperature <= 25085);
  assert(r.humidity > 63000 && r.humidity < 64000);
  mock::registers[{0x77,0x88}] = std::vector<uint8_t>(26, 0xff);
  assert(!read_sensor("bme280",r) && r.error == 2);
  mock::registers[{0x77,0x88}] = cal;
  const auto humidity_cal = mock::registers[{0x77,0xe1}];
  mock::registers[{0x77,0xe1}] = std::vector<uint8_t>(7, 0);
  assert(!read_sensor("bme280",r) && r.error == 2);
  mock::registers[{0x77,0xe1}] = humidity_cal;
  assert(read_sensor("bme280",r));
  mock::registers[{0x77,0xd0}] = {0x58}; // BMP280 is rejected.
  assert(!read_sensor("bme280",r) && r.error == 2);
  // BMP280 accepts both I2C addresses, reports Bosch reference T=25.08 C,
  // but never reports a fabricated humidity value.
  mock::registers[{0x77,0xfa}] = {0x7e,0xed,0x00};
  assert(read_sensor("bmp280",r));
  assert(r.error == 0 && r.temperature >= 25080 && r.temperature <= 25085);
  assert(r.humidity == NO_HUMIDITY);
  assert(mock::writes.back() == std::vector<uint8_t>({0xf4,0x21}));
  mock::registers[{0x77,0xfa}] = {0x80, 0x00, 0x00}; // ADC_T=0x80000 invalid.
  assert(!read_sensor("bmp280",r) && r.error == 2);
  mock::registers[{0x77,0xfa}] = {0x7e, 0xed, 0x00};
  mock::registers[{0x77,0xd0}] = {0x60}; // A BME280 must not be misidentified.
  assert(!read_sensor("bmp280",r) && r.error == 2);
  mock::clear();
  mock::registers[{0x76,0xd0}] = {0x58};
  mock::registers[{0x76,0xf3}] = {0};
  mock::registers[{0x76,0x88}] = cal;
  mock::registers[{0x76,0xfa}] = {0x7e,0xed,0x00};
  assert(read_sensor("bmp280",r));
  assert(r.temperature >= 25080 && r.temperature <= 25085);
  assert(r.humidity == NO_HUMIDITY);
  mock::registers[{0x76,0xf3}] = {0x08}; // Busy during entire retry window.
  assert(!read_sensor("bmp280",r) && r.error == 2);
  mock::registers[{0x76,0xf3}] = {0};
  mock::registers[{0x76,0x88}] = {0xff,0xff,0xff,0xff,0xff,0xff};
  assert(!read_sensor("bmp280",r) && r.error == 2);
  uint8_t dht11_sample[] = {45,5,23,4,77};
  assert(decode_dht(dht11_sample,false,r));
  assert(r.temperature == 23400 && r.humidity == 45500);
  uint8_t dht22_sample[] = {2,43,128,123,40}; // 55.5%, -12.3 C
  assert(decode_dht(dht22_sample,true,r));
  assert(r.temperature == -12300 && r.humidity == 55500);
  dht22_sample[4] ^= 1;
  assert(!decode_dht(dht22_sample,true,r) && r.error == 1);
  uint8_t ds[] = {0x90,0xfc,0x4b,0x46,0x7f,0xff,0x0c,0x10,0}; // -55 C
  ds[8] = dallas_crc(ds,8);
  assert(decode_ds18b20(ds,r));
  assert(r.temperature == -55000 && r.humidity == NO_HUMIDITY);
  ds[8] ^= 1;
  assert(!decode_ds18b20(ds,r) && r.error == 1);
  assert(s12(0xfff) == -1 && s12(0x800) == -2048 && s12(0x7ff) == 2047);
  assert(sizeof(Record) == 56 && sizeof(Slot) == 64);
  assert(NO_HUMIDITY < -100000); // Distinct from a valid zero-percent sample.

  // Hardened bus: ESP32-C3 uses a 5-bit exponent, not the ESP32 0xFFFFF value.
  // A rejected filter/timeout only reduces margin and must keep the bus ready.
  {
    mock::clear();
    mock::samples[0x44] = {0xbe,0xef,0x92,0xbe,0xef,0x92};
    Record sample{};
    assert(read_sensor("sht4x", sample));
    assert((mock::filters == std::vector<int>{7}));
    assert((mock::set_timeouts == std::vector<int>{I2C::stretch_timeout}));
    assert(mock::set_timeouts.front() == 23);
    mock::fail_filter_enable = ESP_ERR_INVALID_ARG;
    mock::fail_set_timeout = ESP_ERR_INVALID_ARG;
    assert(read_sensor("sht4x", sample) && sample.error == 0 && mock::live_bus == 0);
  }
  // Stuck SDA is released by slow clock pulses; stuck SCL cannot be recovered.
  {
    mock::clear();
    mock::stuck_pin = GPIO_NUM_6;
    mock::sda_release_after_scl_pulses = 3;
    assert(recover_i2c(true));
    assert(mock::stuck_pin == -1);
    mock::clear();
    mock::stuck_pin = GPIO_NUM_7;
    assert(!recover_i2c(true));
    for (const auto pin : {GPIO_NUM_6, GPIO_NUM_7})
      assert(std::find(mock::gpio_resets.begin(), mock::gpio_resets.end(), pin) !=
             mock::gpio_resets.end());
  }
  // One NACK on the data read is absorbed by wait(10) plus one extra read.
  {
    mock::clear();
    mock::samples[0x44] = {0xbe,0xef,0x92,0xbe,0xef,0x92};
    mock::nack_reads = 1;
    Record sample{};
    assert(read_sensor("sht4x", sample) && sample.error == 0 && mock::reads == 2);
  }
  // A CRC frame error must also trigger recovery before the next constructor.
  {
    mock::clear();
    mock::samples[0x44] = {0xbe,0xef,0x00,0xbe,0xef,0x92};
    Record sample{}; unsigned n = 0;
    assert(!read_sensor_retry("sht4x", sample,
                              [&] { return mock::gpio_resets.size() >= 8; }, &n));
    assert(n == 1 && mock::set_timeouts.size() == 1); // Recovery before bus 2, not in it.
  }
  // NACK on soft-reset does not abort the retry attempt.
  {
    mock::clear();
    mock::samples[0x44] = {0xbe,0xef,0x92,0xbe,0xef,0x92};
    mock::nack_reads = 2;
    mock::nack_write_once = {0x94};
    Record sample{}; unsigned n = 0;
    assert(read_sensor_retry("sht4x", sample, [] { return false; }, &n));
    assert(n == 2 && sample.error == 0);
    assert(std::find(mock::writes.begin(), mock::writes.end(),
                     std::vector<uint8_t>({0x94})) != mock::writes.end());
  }
  // AHT20: 0xBA reset on retry, and stuck rail frames are rejected.
  {
    mock::clear();
    std::vector<uint8_t> aht = {0x08,0x80,0,0x08,0,0};
    aht.push_back(crc8(aht.data(), aht.size()));
    mock::samples[0x38] = aht;
    mock::fail_reads = 1;
    Record sample{}; unsigned n = 0;
    assert(read_sensor_retry("aht20", sample, [] { return false; }, &n));
    assert(n == 2 && sample.error == 0);
    assert(!mock::writes.empty() && mock::writes.front() == std::vector<uint8_t>({0xba}));
    for (auto stuck : {std::vector<uint8_t>{0x08,0,0,0,0,0},
                       std::vector<uint8_t>{0x08,0xff,0xff,0xff,0xff,0xff}}) {
      mock::clear();
      stuck.push_back(crc8(stuck.data(), stuck.size()));
      mock::samples[0x38] = stuck;
      Record bad{};
      assert(!read_sensor("aht20", bad) && bad.error == 2);
    }
  }
  // Bosch: IIR filter explicitly disabled; timeout short-circuits the scan.
  {
    mock::clear();
    mock::registers[{0x77,0xd0}] = {0x58};
    mock::registers[{0x77,0xf3}] = {0};
    mock::registers[{0x77,0x88}] = cal;
    mock::registers[{0x77,0xfa}] = {0x7e,0xed,0x00};
    Record sample{};
    assert(read_sensor("bmp280", sample) && sample.error == 0);
    assert(std::find(mock::writes.begin(), mock::writes.end(),
                     std::vector<uint8_t>({0xf5,0x00})) != mock::writes.end());
    mock::clear();
    mock::registers[{0x77,0xd0}] = {0x60};
    mock::registers[{0x77,0xf3}] = {0};
    mock::registers[{0x77,0x88}] = cal;
    mock::registers[{0x77,0xe1}] = {0x6a,0x01,0,0x14,0x25,0x03,0x1e};
    mock::registers[{0x77,0xf7}] = {0x80,0,0,0x7e,0xed,0,0x7e,0x01};
    assert(read_sensor("bme280", sample) && sample.error == 0);
    assert(std::find(mock::writes.begin(), mock::writes.end(),
                     std::vector<uint8_t>({0xf5,0x00})) != mock::writes.end());
    mock::clear();
    mock::registers[{0x77,0xd0}] = {0x60};
    mock::reg_timeouts = 1;
    assert(!read_sensor("bme280", sample));
    assert((mock::reg_reads == std::vector<int>{0x76 * 256 + 0xd0}));
    mock::clear();
    mock::registers[{0x77,0xd0}] = {0x60};
    mock::registers[{0x77,0xf3}] = {0};
    mock::registers[{0x77,0x88}] = cal;
    mock::registers[{0x77,0xe1}] = {0x6a,0x01,0,0x14,0x25,0x03,0x1e};
    mock::registers[{0x77,0xf7}] = std::vector<uint8_t>(8, 0);
    assert(!read_sensor("bme280", sample) && sample.error == 2);
    mock::registers[{0x77,0xf7}] = std::vector<uint8_t>(8, 0xff);
    assert(!read_sensor("bme280", sample) && sample.error == 2);
    mock::clear();
    mock::registers[{0x77,0xd0}] = {0x58};
    mock::registers[{0x77,0xf3}] = {0};
    mock::registers[{0x77,0x88}] = cal;
    mock::registers[{0x77,0xfa}] = {0,0,0};
    assert(!read_sensor("bmp280", sample) && sample.error == 2);
  }
  // GPIO5 is always reset to floating after DHT / 1-Wire, even on failure.
  {
    mock::clear();
    mock::stuck_pin = GPIO_NUM_5;
    mock::pin_pull_mode[GPIO_NUM_5] = GPIO_PULLUP_ONLY;
    Record wire{};
    assert(!read_sensor("dht11", wire));
    assert(mock::pin_pull_mode[GPIO_NUM_5] == GPIO_FLOATING);
    assert(std::count(mock::gpio_resets.begin(), mock::gpio_resets.end(), GPIO_NUM_5) >= 1);
    mock::clear();
    mock::stuck_pin = GPIO_NUM_5;
    mock::pin_pull_mode[GPIO_NUM_5] = GPIO_PULLUP_ONLY;
    assert(!read_sensor("ds18b20", wire));
    assert(mock::pin_pull_mode[GPIO_NUM_5] == GPIO_FLOATING);
    assert(std::count(mock::gpio_resets.begin(), mock::gpio_resets.end(), GPIO_NUM_5) >= 1);
  }
  std::cout << "sensor protocol vectors, CRC, missing devices, BME and BMP280 compensation passed\n";
}
