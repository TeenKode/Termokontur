const test = require("node:test");
const assert = require("node:assert/strict");
const {createHash, webcrypto} = require("node:crypto");
globalThis.crypto = webcrypto;

const ready = "TK READY uart0=1 usb=0 window_ms=350";
const bootId = "00000000000000a1";
const publicKey = "04" + "01".repeat(64);
const fingerprint = createHash("sha256").update(Buffer.from(publicKey, "hex")).digest("hex");
const hardwareId = "0123456789ab";
const device = {id:"sensor", hardware_id:hardwareId, identity_fingerprint:fingerprint,
  enabled:true, config:{enabled:true}, name:"Стенд", building:"Школа", room_name:"Тест"};

async function fixture(cycles, options = {}) {
  const {runDeliveryTest, summarizeDelivery} = await import("../termokontur/static/firmware-delivery.mjs");
  const controller = new AbortController();
  const lines = new EventTarget();
  const emit = line => lines.dispatchEvent(Object.assign(new Event("line"), {detail:line}));
  const records = new Map();
  const history = [], repeatFlags = [];
  const connection = {async request(cmd, args) {
    history.push(cmd);
    if (cmd === "hold") {
      assert.equal(args.seconds, 15);
      return {};
    }
    if (cmd === "hello") return {protocol:1, public_key:publicKey, fingerprint,
      hardware_id:hardwareId, delivery_test:true, delivery_stats:!options.legacy};
    assert.equal(cmd, "delivery_test");
    const seq = repeatFlags.push(args.repeat);
    setImmediate(() => {
      if (!options.legacy) emit("TK WIFI attempt=connect");
      const record = {seq, boot_id:bootId, error:"", attempts:1};
      if (seq === 1 && options.faults) {
        emit("TK WIFI result=failed reason=association");
        emit("TK WIFI attempt=connect");
        emit("SENSOR: sht4x attempt 1/3 failed: error=2 io_status=263");
        record.attempts = 2;
        emit("TK NET stage=tls result=timeout dns_ms=12 tcp_ms=2 tls_ms=12000");
        emit("HTTPS: /api/sensors/bootstrap failed at open (open=ESP_ERR_HTTP_CONNECT, HTTP -1)");
        emit("HTTPS: retry 2/3 for /api/sensors/bootstrap, remaining=32000 ms");
        emit("TK NET stage=tls result=ok dns_ms=0 tcp_ms=2 tls_ms=200");
      }
      if (seq === 2 && options.faults) {
        emit("TK NET stage=tcp result=failed dns_ms=15 tcp_ms=11000 tls_ms=-1");
        emit("HTTPS: /api/sensors/devices/test/sync failed at open (open=ESP_ERR_HTTP_CONNECT, HTTP -1)");
      } else {
        records.set(seq, record);
      }
      if (seq === 3 && options.faults) records.set(2, {seq:2, boot_id:bootId, error:""});
      emit("TK MEASURE " + JSON.stringify(record));
      if (seq === 3 && options.faults)
        emit("HTTPS: /api/sensors/devices/test/sync failed at response_headers (open=ESP_OK, HTTP -1)");
      // In cycle three the server accepted the records, but this response was lost.
      const ack = options.faults && (seq === 2 || seq === 3) ? 2 : seq + 1;
      emit("TK SYNC result=" + (ack > seq ? "ok" : "failed") +
        " ack_seq=" + ack + " error=" + (ack > seq ? "-" : "https_response_failed"));
      if (args.repeat) setImmediate(() => emit(ready));
    });
    return {seq, boot_id:bootId};
  }};
  const readCounts = new Map();
  const attempts = await runDeliveryTest(connection, lines, {
    signal:controller.signal, cycles,
    listDevices:async () => [device],
    readRecord:async (id, seq) => {
      assert.equal(id, device.id);
      readCounts.set(seq, (readCounts.get(seq) || 0) + 1);
      if (options.faults && seq === 1 && readCounts.get(1) === 1) throw Error("panel timed out");
      if (options.wrongBoot && seq === cycles) return {...records.get(seq), boot_id:"00000000000000b2"};
      return records.get(seq);
    },
    onState:message => {
      if (message.startsWith("Ждём")) setImmediate(() => emit(ready));
    },
    onTrial:() => {},
  }).finally(() => controller.abort());
  return {attempts, summary:summarizeDelivery(attempts), history, repeatFlags, readCounts};
}

for (const cycles of [3, 10, 30]) {
  test(`UART delivery runs exactly ${cycles} cycles`, async () => {
    const result = await fixture(cycles);
    assert.equal(result.summary.immediate, cycles);
    assert.deepEqual(result.repeatFlags, [...Array(cycles - 1).fill(true), false]);
    assert.equal(result.history.filter(cmd => cmd === "hold").length, cycles);
  });
}

test("delivery counts failures before recovery and verifies a lost ACK against the server journal", async () => {
  const {attempts, summary, readCounts} = await fixture(10, {faults:true});
  assert.equal(summary.immediate, 8);
  assert.equal(summary.recovered, 2);
  assert.equal(summary.stored, 10);
  assert.equal(summary.httpRetries, 1);
  assert.equal(summary.wifiRetries, 1);
  assert.equal(summary.measurementRetries, 1);
  assert.deepEqual(summary.errors, {"Wi-Fi":1, sensor_io:1, TLS:1, journal:1, TCP:1, HTTP:1});
  assert.equal(summary.measurementErrors, 0);
  assert.equal(attempts[0].journalUnavailable, false);
  assert.equal(readCounts.get(1), 2);
  assert.equal(readCounts.get(2), 2);
  assert.equal(attempts[2].acknowledged, false);
  assert.equal(attempts[2].recovered, true);
});

test("an ACK and a matching sequence never confirm another boot's sample", async () => {
  const {summary} = await fixture(3, {legacy:true, wrongBoot:true});
  assert.equal(summary.immediate, 2);
  assert.equal(summary.recovered, 0);
  assert.equal(summary.stored, 2);
  assert.equal(summary.wifiRetries, null);
});

test("the final journal check finds records received without a board ACK", async () => {
  const {summary, readCounts} = await fixture(3, {faults:true});
  assert.equal(summary.immediate, 1);
  assert.equal(summary.recovered, 0);
  assert.equal(summary.stored, 3);
  assert.equal(readCounts.get(2), 2);
});

test("invalid counts and cancellation never start a delivery RPC", async () => {
  const {runDeliveryTest} = await import("../termokontur/static/firmware-delivery.mjs");
  const controller = new AbortController();
  const connection = {request:async () => assert.fail("unexpected RPC")};
  const options = {signal:controller.signal, cycles:4, listDevices:async () => [device],
    onState:() => queueMicrotask(() => controller.abort())};
  await assert.rejects(runDeliveryTest(connection, new EventTarget(), options), /3, 10 или 30/);
  await assert.rejects(runDeliveryTest(connection, new EventTarget(), {...options, cycles:3}),
    {name:"AbortError"});
});
