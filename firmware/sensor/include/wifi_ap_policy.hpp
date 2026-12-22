#pragma once
#include <algorithm>
#include <array>
#include <cstdint>
#include <cstring>

namespace sensor::wifi {
enum class Scan { fast, all };
struct Loss { unsigned reason = 0; bool had_link = false; };
constexpr const char *reason_name(unsigned r) {
  switch (r) {
    case 1: return "UNSPECIFIED"; case 2: return "AUTH_EXPIRE";
    case 3: return "AUTH_LEAVE"; case 4: return "ASSOC_EXPIRE";
    case 5: return "ASSOC_TOOMANY"; case 8: return "ASSOC_LEAVE";
    case 15: return "4WAY_HANDSHAKE_TIMEOUT"; case 39: return "TIMEOUT";
    case 200: return "BEACON_TIMEOUT"; case 201: return "NO_AP_FOUND";
    case 202: return "AUTH_FAIL"; case 203: return "ASSOC_FAIL";
    case 204: return "HANDSHAKE_TIMEOUT"; case 205: return "CONNECTION_FAIL";
    case 210: return "NO_AP_FOUND_W_COMPATIBLE_SECURITY";
    case 211: return "NO_AP_FOUND_IN_AUTHMODE_THRESHOLD";
    case 212: return "NO_AP_FOUND_IN_RSSI_THRESHOLD";
    default: return "UNKNOWN";
  }
}
constexpr bool transient_prelink(unsigned r) {
  return r==2 || r==4 || r==5 || r==15 || r==39 || r==200 || r==201 ||
         r==203 || r==204 || r==205;
}
// Per join only; no persisted channel, BSSID, counters or network inventory.
// Two full scans at most, >=20s apart, and only if at least 8s remain.
struct Selection {
  unsigned misses = 0, full = 0;
  int64_t next_full = 0;
  Scan choose(int64_t now, int64_t end) {
    if (misses < 2 || full >= 2 || now < next_full || end-now < 8000000)
      return Scan::fast;
    misses = 0; ++full; next_full = now + 20000000;
    return Scan::all;
  }
  void failed(bool accepted, bool pre_dhcp, bool stage_timeout, Loss l) {
    if (accepted && pre_dhcp && !l.had_link && (stage_timeout || transient_prelink(l.reason)))
      misses = std::min(2U, misses + 1);
    else misses = 0;
  }
};
// Ordinals in volatile RAM, assigned only for an attempted AP from a driver
// event. Never print/persist addresses or scan lists. 0 means unavailable.
struct ApAliases {
  std::array<std::array<uint8_t,6>,8> ids{};
  unsigned count = 0;
  unsigned alias(const uint8_t *id) {
    if (!id || (id[0] & 1) || std::all_of(id,id+6,[](uint8_t b){return !b;})) return 0;
    for (unsigned j=0;j<count;++j)
      if (!std::memcmp(ids[j].data(),id,6)) return j+1;
    if (count == ids.size()) return 0;
    std::memcpy(ids[count].data(),id,6); return ++count;
  }
};
struct AttemptTrace {
  unsigned number = 0, ap = 0, channel = 0, reason = 0;
  int64_t start = 0;
  bool active = false, had_link = false, got_ip = false;
  void begin(unsigned n, int64_t now) {
    *this = {}; number=n; start=now; active=true;
  }
  bool associate(unsigned peer, unsigned ch) {
    if (!active) return false;
    had_link=true; ap=peer; channel=ch; return true;
  }
  bool ipv4() {
    if (!active || !had_link) return false;
    got_ip=true; return true;
  }
  bool disconnect(unsigned r, unsigned peer) {
    if (!active) return false;
    active=false; reason=r;
    if (!peer || peer!=ap) channel=0;
    ap=peer; return true;
  }
  const char *stage() const { return got_ip ? "ipv4" : had_link ? "dhcp" : "association"; }
};
} // namespace sensor::wifi
