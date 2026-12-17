#pragma once
#include <algorithm>
#include <cstdint>
#include <string>
#include <string_view>

namespace sensor {
// Persistent NVS structures: preserve field order, types and defaults.
// Any schema change requires an explicit migration.
struct Config {
  uint32_t version = 1, measure_s = 1800, send_s = 86400, cool_s = 1800,
           wifi_budget_s = 45;
  uint32_t wifi_min_mv = 0, cutoff_mv = 3300, ota_min_mv = 3600,
           tx_qdbm = 34, adc_scale_ppm = 2000000;
  bool enabled = true;
};
struct State {
  uint64_t next = 1, ack = 1, lost_base = 0;
  uint32_t boots = 0, ota_failures = 0, ota_generation = 0;
  int64_t saved_time = 0;
};

inline bool same_config(const Config &a, const Config &b) {
  return a.version == b.version && a.measure_s == b.measure_s && a.send_s == b.send_s &&
         a.cool_s == b.cool_s && a.wifi_budget_s == b.wifi_budget_s &&
         a.wifi_min_mv == b.wifi_min_mv && a.cutoff_mv == b.cutoff_mv &&
         a.ota_min_mv == b.ota_min_mv && a.tx_qdbm == b.tx_qdbm &&
         a.adc_scale_ppm == b.adc_scale_ppm && a.enabled == b.enabled;
}

// Publish a replacement only after its complete provision blob is committed.
// A failed proof never reaches this function; a failed save restores RAM too.
template<class Save>
bool commit_credential(std::string &current, std::string replacement, Save save) {
  if (replacement.empty()) return false;
  current.swap(replacement);
  if (save()) return true;
  current.swap(replacement);
  return false;
}

// An absent config is represented by the current candidate unchanged.
// Never advance the in-memory version ahead of the durable one.
template<class Save>
bool accept_config(Config &current, const Config &candidate, Save save) {
  if (candidate.version < current.version || same_config(candidate, current)) return true;
  if (!save(candidate)) return false;
  current = candidate;
  return true;
}

// Compare logical fields, not padding bytes in the legacy native envelope.
inline bool same_state(const State &a, const State &b) {
  return a.next == b.next && a.ack == b.ack && a.lost_base == b.lost_base &&
         a.boots == b.boots && a.ota_failures == b.ota_failures &&
         a.ota_generation == b.ota_generation && a.saved_time == b.saved_time;
}
// RTC only. Retain the absolute high-water mark rather than adding a delta
// twice if a failed NVS commit actually became visible on the next wake.
struct WakeCounter {
  uint32_t pending = 0;
  void advance(State &state) {
    state.boots = std::max(state.boots, pending);
    if (state.boots != UINT32_MAX) ++state.boots;
    pending = state.boots;
  }
  void committed(const State &stored) {
    if (stored.boots >= pending) pending = 0;
  }
};

class StateCheckpoint {
  State persisted{};
  bool known = false;
public:
  void loaded(const State &value) { persisted = value; known = true; }
  template<class Write>
  bool save(const State &value, Write write) {
    if (known && same_state(persisted, value)) return true;
    if (!write(value)) {
      // nvs_set_blob may have succeeded before nvs_commit failed. The
      // previous cached state is no longer known to match the storage.
      known = false;
      return false;
    }
    loaded(value);
    return true;
  }
};
inline bool valid_config(const Config &c) {
  return c.version && c.version <= 2147483647 && c.measure_s >= 1 &&
         c.measure_s <= 604800 && c.send_s >= 1 && c.send_s <= 604800 &&
         c.cool_s <= 86400 && c.wifi_budget_s >= 1 && c.wifi_budget_s <= 600 &&
         c.cutoff_mv >= 3000 && c.cutoff_mv <= 4200 &&
         (c.wifi_min_mv == 0 || (c.wifi_min_mv >= c.cutoff_mv && c.wifi_min_mv <= 4200)) &&
         c.ota_min_mv >= std::max<uint32_t>(3300, c.cutoff_mv) &&
         c.ota_min_mv <= 4200 && c.tx_qdbm >= 8 && c.tx_qdbm <= 78 &&
         c.adc_scale_ppm >= 1600000 && c.adc_scale_ppm <= 2400000;
}
inline bool valid_local_config(Config c) {
  // Version zero is the factory configuration before server confirmation.
  if (!c.version) c.version = 1;
  return valid_config(c);
}
// Only a genuinely absent record may bypass recovery. A present but
// unreadable record could contain a partially applied setup transaction.
inline bool provision_recovery_allowed(bool absent, bool valid_size,
                                       int read_result, bool valid_json) {
  return absent || (valid_size && read_result == 1 && valid_json);
}
// An interrupted setup can have an invalid old config but a complete new
// intent. Judge the actual durable bytes *after* replay, not the stale read.
inline bool ota_config_ready(int initial_read, int final_read,
                             const Config &stored, const Config &active) {
  if (final_read == 0) return initial_read == 0 && active.version == 0;
  return final_read == 1 && valid_local_config(stored) && same_config(stored, active);
}

// A missing/failed setup cannot establish whether a legacy journal was
// registered, even at ack=1. A working anonymous setup is not a recovery.
inline bool orphaned_archive(bool provisioned, bool has_owner, bool readable,
                             uint64_t next, bool pending) {
  return !provisioned && !has_owner && (!readable || next > 1 || pending);
}

enum class ProvisionStatus { absent, invalid, ready };

// Pending OTA validation is local only. Missing factory settings are normal on
// a new board, but not when an existing journal needs its original registration.
inline bool ota_setup_ready(ProvisionStatus provision, bool owner_corrupt,
                            std::string_view owner, std::string_view device,
                            uint64_t ack, uint64_t next) {
  if (provision == ProvisionStatus::invalid || owner_corrupt ||
      (!owner.empty() && !device.empty() && owner != device))
    return false;
  if (provision == ProvisionStatus::absent)
    return owner.empty() && ack == 1 && next == 1;
  // Older boards can restore a missing owner from the saved registration.
  return !owner.empty() || !device.empty() || ack == 1;
}

template<class Check, class Confirm, class Rollback>
bool verify_pending_image(Check check, Confirm confirm, Rollback rollback) {
  if (!check()) rollback("local storage self-test failed");
  else if (!confirm()) rollback("confirmation failed");
  else return true;
  return false; // A failed rollback must not fall through to normal work.
}

// The intent contains the complete new provisioning JSON, Config and clock.
// A caller must not begin normal work until all three idempotent steps succeed.
template<class SaveConfig, class SaveState, class ClearIntent>
bool finish_setup_transaction(SaveConfig config, SaveState state, ClearIntent clear) {
  return config() && state() && clear();
}
} // namespace sensor
