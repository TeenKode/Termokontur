#include "device_config.hpp"
#include "blob_codec.hpp"
#include "policy.hpp"
#include <cassert>
#include <cstring>
#include <iostream>
#include <string>

int main() {
  sensor::Config config{};
  assert(sensor::valid_config(config));
  assert(config.measure_s == 1800 && config.send_s == 86400);
  sensor::Config unconfirmed;
  unconfirmed.version = 0;
  assert(!sensor::valid_config(unconfirmed) && sensor::valid_local_config(unconfirmed));
  assert(!sensor::same_config(unconfirmed, config));
  assert(sensor::ota_config_ready(0, 0, config, unconfirmed));
  assert(sensor::ota_config_ready(-1, 1, config, config)); // intent repaired config
  assert(!sensor::ota_config_ready(-1, -1, config, unconfirmed));
  assert(!sensor::ota_config_ready(1, 0, config, unconfirmed));
  assert(!sensor::ota_config_ready(-1, 1, config, unconfirmed));
  assert(!sensor::orphaned_archive(false, false, true, 1, false)); // factory
  assert(!sensor::orphaned_archive(true, false, true, 9, false)); // pending approval
  assert(!sensor::orphaned_archive(false, true, true, 9, false)); // known card
  assert(sensor::orphaned_archive(false, false, true, 9, false)); // unacked legacy
  assert(sensor::orphaned_archive(false, false, true, 1, true)); // retained sample
  assert(sensor::orphaned_archive(false, false, false, 1, false)); // scan failed
  auto server_v1 = config;
  server_v1.enabled = false;
  assert(!sensor::same_config(config, server_v1));
  config.cutoff_mv = 3000;
  config.wifi_min_mv = 0;
  assert(sensor::valid_config(config));
  config.wifi_min_mv = 2999;
  assert(!sensor::valid_config(config));
  config.wifi_min_mv = 3000;
  config.ota_min_mv = 3299;
  assert(!sensor::valid_config(config));
  config.ota_min_mv = 3300;
  assert(sensor::valid_config(config));
  config.measure_s = 0;
  assert(!sensor::valid_config(config));

  {
    // A transient proxy 401 must not erase the previous registration.
    std::string saved = "old", live = saved;
    int writes = 0, attempts = 0;
    bool renewed = false;
    auto send = [&](bool &rejected) -> std::string {
      ++attempts;
      rejected = live == "old";
      return rejected ? "" : "ack";
    };
    auto replace = [&] {
      return sensor::commit_credential(live, "new", [&] { ++writes; saved = live; return true; });
    };
    assert(sensor::sync_with_renewal(renewed, send, [] { return false; }).empty());
    assert(renewed && writes == 0 && saved == "old" && live == saved);
    assert(sensor::sync_with_renewal(renewed, send, replace).empty());
    assert(attempts == 2 && writes == 0);
    assert(!sensor::commit_credential(live, "new", [] { return false; }));
    assert(saved == "old" && live == saved);
    live = saved; // deep sleep
    renewed = false;
    assert(sensor::sync_with_renewal(renewed, send, replace) == "ack");
    assert(attempts == 4 && writes == 1 && saved == "new" && live == saved);
    assert(sensor::sync_with_renewal(renewed, send, replace) == "ack");
    assert(writes == 1 && attempts == 5);
  }
  {
    sensor::Config current{}, update{};
    update.version = 2;
    update.measure_s = 60;
    int attempts = 0;
    auto fail = [&](const sensor::Config &) { ++attempts; return false; };
    assert(sensor::accept_config(current, current, fail));
    assert(sensor::accept_config(current, unconfirmed, fail));
    assert(attempts == 0);
    assert(!sensor::accept_config(current, update, fail));
    assert(attempts == 1 && current.version == 1 && current.measure_s == 1800);
    assert(sensor::accept_config(current, update, [](const auto &) { return true; }));
    assert(sensor::same_config(current, update));
  }
  sensor::State state{};
  state.next = 197;
  state.ack = 180;
  state.saved_time = 1795520000;
  auto encoded = sensor::encode_blob(&state, sizeof state);
  // Check the legacy envelope independently, not only an encode/decode round trip.
  uint32_t schema = 1, checksum = sensor::crc32(&state, sizeof state);
  assert(encoded.size() == sizeof state + 8);
  assert(!memcmp(encoded.data(), &schema, 4));
  assert(!memcmp(encoded.data() + 4, &checksum, 4));
  assert(!memcmp(encoded.data() + 8, &state, sizeof state));
  sensor::State restored{};
  assert(sensor::decode_blob(encoded, &restored, sizeof restored));
  assert(restored.next == 197 && restored.ack == 180 && restored.saved_time == 1795520000);
  const auto original = encoded;
  for(size_t i = 0; i < original.size(); ++i) {
    encoded = original;
    encoded[i] ^= 1;
    assert(!sensor::decode_blob(encoded, &restored, sizeof restored));
    assert(restored.next == 197 && restored.ack == 180);
  }
  encoded = original;
  encoded.pop_back();
  assert(!sensor::decode_blob(encoded, &restored, sizeof restored));
  // A missing record is safe; any failure reading an existing record
  // must prevent normal operation, even if no intent can be decoded.
  assert(sensor::provision_recovery_allowed(true, false, 0, false));
  assert(sensor::provision_recovery_allowed(false, true, 1, true));
  for (int result : {-1, 0, 1}) {
    assert(!sensor::provision_recovery_allowed(false, false, result, true));
    assert(!sensor::provision_recovery_allowed(false, true, result, false));
    if (result != 1)
      assert(!sensor::provision_recovery_allowed(false, true, result, true));
  }
  {
    using sensor::ProvisionStatus;
    using sensor::ota_setup_ready;
    const auto id = "tk-0000000000000001", other = "tk-0000000000000002";
    const auto ready = ProvisionStatus::ready, absent = ProvisionStatus::absent;
    assert(ota_setup_ready(absent, false, "", "", 1, 1));
    assert(!ota_setup_ready(absent, false, "", "", 1, 2));
    assert(!ota_setup_ready(absent, false, id, "", 1, 1));
    assert(!ota_setup_ready(ready, false, "", "", 2, 2));
    assert(ota_setup_ready(ready, false, "", id, 2, 2));
    const auto boot = [](bool storage_ok, bool confirm_ok) {
      std::string calls;
      const bool confirmed = sensor::verify_pending_image(
          [&] { calls += 'S'; return storage_ok; },
          [&] { calls += 'C'; return confirm_ok; },
          [&](const char *) { calls += 'R'; });
      assert(confirmed == (storage_ok && confirm_ok));
      return calls;
    };
    assert(boot(ota_setup_ready(ProvisionStatus::invalid, false, id, id, 2, 3), true) == "SR");
    assert(boot(ota_setup_ready(ready, true, "", id, 2, 3), true) == "SR");
    assert(boot(ota_setup_ready(ready, false, id, other, 2, 3), true) == "SR");
    assert(boot(ota_setup_ready(ready, false, id, id, 2, 3), false) == "SCR");
    assert(boot(ota_setup_ready(ready, false, id, id, 2, 3), true) == "SC");
  }
  // Model a reboot after each component commit: the intent stays durable
  // until every component has been applied. Reapplying is idempotent.
  for (int cut = 0; cut <= 3; ++cut) {
    int stored_config = 1, stored_epoch = 1;
    bool intent = true;
    int steps = 0;
    const auto attempt = [&](int budget) {
      steps = 0;
      return sensor::finish_setup_transaction(
          [&] { if (steps++ >= budget) return false; stored_config = 2; return true; },
          [&] { if (steps++ >= budget) return false; stored_epoch = 2; return true; },
          [&] { if (steps++ >= budget) return false; intent = false; return true; });
    };
    assert(attempt(cut) == (cut == 3));
    assert(intent == (cut != 3));
    if (intent) assert(attempt(3));
    assert(stored_config == 2 && stored_epoch == 2 && !intent);
  }
  {
    // Existing NVS bytes remain authoritative; a normal measurement
    // coalesces the boot counter and next-sequence update into one write.
    sensor::StateCheckpoint checkpoint;
    sensor::State stored{};
    checkpoint.loaded(stored);
    unsigned writes = 0;
    bool fail = false;
    auto write = [&](const sensor::State &value) {
      ++writes;
      if (fail) return false;
      stored = value;
      return true;
    };
    assert(checkpoint.save(stored, write) && writes == 0);
    sensor::State candidate = stored;
    ++candidate.boots;
    ++candidate.next;
    assert(checkpoint.save(candidate, write) && writes == 1);
    assert(stored.boots == 1 && stored.next == 2);
    assert(checkpoint.save(candidate, write) && writes == 1);
    ++candidate.ack;
    fail = true;
    assert(!checkpoint.save(candidate, write) && writes == 2);
    assert(stored.ack == 1);
    fail = false;
    assert(checkpoint.save(candidate, write) && writes == 3 && stored.ack == 2);
    candidate.saved_time = 1795520000;
    assert(checkpoint.save(candidate, write) && writes == 4);
    candidate.ota_failures = 1;
    assert(checkpoint.save(candidate, write) && writes == 5);
    candidate.ota_generation = 1;
    assert(checkpoint.save(candidate, write) && writes == 6);
    candidate.lost_base = 1;
    assert(checkpoint.save(candidate, write) && writes == 7);
    ++candidate.boots; // explicit reboot: checkpoint before RTC resets
    assert(checkpoint.save(candidate, write) && writes == 8);
    // A genuinely absent NVS state must be written, even when all default.
    sensor::StateCheckpoint absent;
    assert(absent.save(sensor::State{}, write) && writes == 9);
  }
  {
    // Deep sleep without work: RTC survives but NVS is read afresh.
    sensor::WakeCounter rtc{};
    sensor::State nvs{}, live{};
    sensor::StateCheckpoint checkpoint;
    unsigned writes = 0;
    auto save = [&](const sensor::State &value) {
      ++writes;
      nvs = value;
      return true;
    };
    for (unsigned i = 1; i <= 100; ++i) {
      live = nvs;
      checkpoint.loaded(live);
      rtc.advance(live);
      assert(live.boots == i && writes == 0);
    }
    ++live.next; // mandatory journal checkpoint includes every idle wake
    assert(checkpoint.save(live, save));
    rtc.committed(live);
    assert(rtc.pending == 0 && nvs.boots == 100 && nvs.next == 2 && writes == 1);
    rtc.advance(live);
    ++live.ack;
    assert(!checkpoint.save(live, [&](const auto &value) { save(value); return false; }));
    live = nvs; // failed commit was visible: do not double-count
    rtc.advance(live);
    assert(live.boots == 102 && live.ack == 2 && writes == 2);
    live.boots = UINT32_MAX;
    rtc.advance(live);
    assert(live.boots == UINT32_MAX);
  }
  {
    // A commit error is ambiguous: the new bytes may already be visible.
    // Retrying the old value must write it, rather than trusting the cache.
    sensor::StateCheckpoint checkpoint;
    sensor::State previous{}, stored = previous;
    checkpoint.loaded(previous);
    auto candidate = previous;
    ++candidate.next;
    unsigned writes = 0;
    assert(!checkpoint.save(candidate, [&](const sensor::State &value) {
      ++writes;
      stored = value;
      return false;
    }));
    assert(stored.next == 2 && writes == 1);
    auto write = [&](const sensor::State &value) {
      ++writes;
      stored = value;
      return true;
    };
    assert(checkpoint.save(previous, write));
    assert(stored.next == 1 && writes == 2);
    assert(checkpoint.save(previous, write) && writes == 2);
    // Even a second failed write leaves the cache unknown.
    assert(!checkpoint.save(candidate, [](const sensor::State &) { return false; }));
    assert(!checkpoint.save(previous, [](const sensor::State &) { return false; }));
    assert(checkpoint.save(previous, write) && writes == 3);
  }
  std::cout << "Persistent config, setup transaction recovery, state checkpoints and legacy NVS envelope checks passed\n";
}
