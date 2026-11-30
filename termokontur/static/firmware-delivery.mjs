import {verifyIdentity} from "./sensor-usb.mjs";

const cycleCounts = [3, 10, 30];

function waitLine(lines, signal, accept, timeout = 0, message = "Плата не ответила.") {
  signal.throwIfAborted();
  return new Promise((resolve, reject) => {
    let timer;
    function finish(callback, value) {
      clearTimeout(timer);
      signal.removeEventListener("abort", abort);
      lines.removeEventListener("line", receive);
      callback(value);
    }
    const abort = () => finish(reject, signal.reason);
    const receive = event => {
      const result = accept(event.detail);
      if (result) finish(resolve, result);
    };
    signal.addEventListener("abort", abort, {once:true});
    lines.addEventListener("line", receive);
    if (timeout) timer = setTimeout(() => finish(reject, Error(message)), timeout);
  });
}

function holdOnWake(connection, lines, signal, timeout) {
  const held = waitLine(lines, signal, line => line.startsWith("TK READY "), timeout,
    "Не дождались повторного пробуждения платы.").then(() => {
    signal.throwIfAborted();
    return connection.request("hold", {seconds:15});
  });
  // The next wake can arrive while the last record is being checked on the server.
  void held.catch(() => {});
  return held;
}

function watchDelivery(lines, signal, wifiStats) {
  let stage = "";
  let failedOpen = false;
  let wifiAttempts = 0, httpRetries = 0, failedSamples = 0;
  let measurement;
  const errors = {};
  const count = kind => { errors[kind] = (errors[kind] || 0) + 1; };
  const failed = kind => { stage = kind; count(kind); };
  const result = (ack, error) => ({
    ack, stage, error, errors, measurement, failedSamples, httpRetries,
    wifiRetries:wifiStats ? Math.max(0, wifiAttempts - 1) : null,
  });
  return waitLine(lines, signal, line => {
    if (line.startsWith("TK WIFI attempt=connect")) wifiAttempts++;
    if (line.startsWith("TK WIFI result=failed")) failed("Wi-Fi");
    if (line.startsWith("HTTPS: retry ")) httpRetries++;
    if (line.startsWith("HTTPS: opening ")) failedOpen = false;
    const network = /^TK NET stage=(dns|tcp|tls) result=(failed|timeout)\b/.exec(line);
    if (network) {
      failedOpen = true;
      failed(network[1].toUpperCase());
    }
    if (/^DNS: lookup .* failed:/.test(line)) {
      failedOpen = true;
      failed("DNS");
    }
    const http = /^HTTPS: \S+ (?:HTTP \d+$|failed at (\w+)\b)/.exec(line);
    if (http) {
      if (http[1] !== "open" || !failedOpen) failed("HTTP");
      failedOpen = false;
    }
    const sampleError = /^SENSOR: \S+ attempt (\d+)\/\d+ failed: error=(1|2)\b/.exec(line);
    if (sampleError) {
      failedSamples = Number(sampleError[1]);
      count(sampleError[2] === "1" ? "sensor_crc" : "sensor_io");
    }
    if (line.startsWith("TK MEASURE ")) {
      try { measurement = JSON.parse(line.slice("TK MEASURE ".length)); }
      catch { measurement = undefined; }
    }
    if (line.startsWith("TK SYNC result=")) {
      const ack = Number(/\back_seq=(\d+)/.exec(line)?.[1]);
      const error = /\berror=([\w-]+)/.exec(line)?.[1];
      if (error === "wifi_unavailable" && stage !== "Wi-Fi") failed("Wi-Fi");
      if (!stage && error && error !== "-") count("sync");
      return result(ack, error);
    }
    if (line.startsWith("TK SLEEP ") || line.startsWith("TK WAKE ")) {
      count("wake");
      return result(null, line.startsWith("TK WAKE ") ? "reset" : "sleep");
    }
    return null;
  }, 645000, "Истекло время ожидания результата отправки.");
}

const sameSample = (record, seq, bootId) => record?.seq === seq && record.boot_id === bootId;

export function summarizeDelivery(attempts) {
  const summary = {completed:attempts.length, immediate:0, recovered:0, stored:0,
    measurementErrors:0, httpRetries:0, wifiRetries:0, measurementRetries:0, errors:{}};
  for (const attempt of attempts) {
    if (attempt.stored) summary.stored++;
    if (attempt.stored && attempt.acknowledged) summary.immediate++;
    if (attempt.recovered) summary.recovered++;
    if (attempt.measurementError) summary.measurementErrors++;
    summary.httpRetries += attempt.httpRetries;
    summary.measurementRetries += attempt.measurementRetries;
    if (attempt.wifiRetries === null) summary.wifiRetries = null;
    else if (summary.wifiRetries !== null) summary.wifiRetries += attempt.wifiRetries;
    for (const [kind, total] of Object.entries(attempt.errors))
      summary.errors[kind] = (summary.errors[kind] || 0) + total;
  }
  return summary;
}

export async function runDeliveryTest(connection, lines,
                                      {signal, cycles = 3, listDevices, readRecord, onState, onTrial}) {
  if (!cycleCounts.includes(cycles)) throw Error("Выберите 3, 10 или 30 циклов.");
  const devices = await listDevices(signal);
  signal.throwIfAborted();
  onState("Ждём пробуждения тестовой платы. Для быстрого старта можно нажать RESET.");
  let held = holdOnWake(connection, lines, signal, 0);
  let deviceId;
  let ack = 0;
  const attempts = [];
  const checkRecord = async attempt => {
    let record;
    try { record = await readRecord(deviceId, attempt.seq, signal); }
    catch {
      signal.throwIfAborted();
      attempt.journalUnavailable = true;
      attempt.errors.journal = (attempt.errors.journal || 0) + 1;
      return;
    }
    signal.throwIfAborted();
    attempt.journalUnavailable = false;
    if (sameSample(record, attempt.seq, attempt.bootId)) {
      attempt.stored = true;
      attempt.measurementError = record.error || "";
    }
  };
  for (let index = 1; index <= cycles; index++) {
    await held;
    signal.throwIfAborted();
    const hello = await connection.request("hello");
    await verifyIdentity(hello);
    signal.throwIfAborted();
    if (!hello.delivery_test) throw Error("Обновите прошивку платы до 1.5.0 или новее для проверки доставки.");
    const device = devices.find(item => item.enabled && item.config?.enabled && item.hardware_id === hello.hardware_id &&
      (!item.identity_fingerprint || item.identity_fingerprint === hello.fingerprint) &&
      !["retired", "rejected", "authorization_pending"].includes(item.status));
    if (!device || (deviceId && device.id !== deviceId)) throw Error("Плата должна быть привязана к активному датчику в этой панели.");
    deviceId = device.id;
    onState(`${device.name} · ${device.building} / ${device.room_name} · цикл ${index} из ${cycles}`);

    const trial = new AbortController();
    const observed = watchDelivery(lines, AbortSignal.any([signal, trial.signal]), hello.delivery_stats === true);
    void observed.catch(() => {});
    let reply, result;
    try {
      reply = await connection.request("delivery_test", {repeat:index < cycles});
      if (!Number.isSafeInteger(reply.seq) || !Number.isSafeInteger(reply.seq + 1) ||
          reply.seq < 1 || typeof reply.boot_id !== "string" || !/^[a-f0-9]{16}$/.test(reply.boot_id)) {
        throw Error("Плата не вернула номер и идентификатор замера.");
      }
      result = await observed;
    } finally {
      trial.abort();
    }

    if (index < cycles) held = holdOnWake(connection, lines, signal, 60000);
    if (Number.isSafeInteger(result.ack)) ack = Math.max(ack, result.ack);
    const sample = sameSample(result.measurement, reply.seq, reply.boot_id) ? result.measurement : null;
    const measurementAttempts = Number.isInteger(sample?.attempts) ?
      sample.attempts : result.failedSamples + (sample && !sample.error ? 1 : 0);
    const attempt = {index, seq:reply.seq, bootId:reply.boot_id, stored:false,
      acknowledged:Number.isSafeInteger(result.ack) && result.ack > reply.seq, stage:result.stage, error:result.error,
      measurementError:sample?.error || "", recovered:false, errors:result.errors,
      httpRetries:result.httpRetries, wifiRetries:result.wifiRetries,
      measurementRetries:Math.max(0, measurementAttempts - 1)};
    await checkRecord(attempt);
    if (attempt.measurementError && !attempt.errors[attempt.measurementError])
      attempt.errors[attempt.measurementError] = 1;
    attempts.push(attempt);
    onTrial(attempt);
  }
  if (attempts.some(attempt => !attempt.stored)) onState("Сверяем записи в журнале сервера…");
  for (const attempt of attempts) {
    if (attempt.stored && (attempt.acknowledged || ack <= attempt.seq)) continue;
    // An interrupted cycle can leave its proposed sequence unused.
    if (attempts.some(later => later.index > attempt.index &&
        later.seq === attempt.seq && later.bootId === attempt.bootId)) continue;
    if (!attempt.stored) await checkRecord(attempt);
    attempt.recovered = attempt.stored && !attempt.acknowledged && ack > attempt.seq;
    if (attempt.measurementError && !attempt.errors[attempt.measurementError])
      attempt.errors[attempt.measurementError] = 1;
    onTrial(attempt);
  }
  return attempts;
}
