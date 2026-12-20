// Исправления для страниц Foundry VTT v13 (build 351). Внедряется через initialization_script
// и выполняется ДО скриптов Foundry на каждой странице окна (/join, /setup, /auth, /game ...).
// Чистый JS (ES2022), без зависимостей. Всё обёрнуто в try/catch: скрипт не должен ломать страницу.
(() => {
  "use strict";
  // Только верхний фрейм и только один раз на страницу
  try {
    if (window.top !== window) return;
  } catch (e) {
    return;
  }
  if (window.__fcFixesLoaded) return;
  try {
    Object.defineProperty(window, "__fcFixesLoaded", { value: true, configurable: false, enumerable: false, writable: false });
  } catch (e) {
    return;
  }

  const TAG = "[fc-fixes]";
  const now = () => Date.now();

  // Настройки (можно поменять из консоли через window.fcFixes.config)
  const config = {
    audioTickMs: 2500,                  // период проверки звука
    audioRetryDelays: [5, 10, 20, 40, 60], // паузы между повторами, с (дальше 60)
    audioMaxAttempts: 6,                // попыток на один источник
    loadingStuckMs: 90000,              // LOADING дольше этого = завис (fetch тела без таймаута)
    notStartedMs: 12000,                // LOADED/NONE/STARTING при playing=true дольше этого
    streamStallMs: 15000,               // поток не двигается дольше этого
    streamPausedMs: 8000,               // <audio> на паузе, хотя Sound в PLAYING
    healthyMs: 5000,                    // столько играет без проблем = успех, сброс счётчика
    imgDelays: [1000, 3000, 9000],      // повторы <img>
    textureDelays: [1500, 4000],        // доп. повторы текстур канваса
    socketPingMs: 20000,
    socketAckTimeoutMs: 10000,
    socketMaxMisses: 2,
    reloadAfterDeadReconnect: true      // как Foundry: разрыв >= 5 с -> перезагрузка, иначе состояние устареет
  };

  const stats = {
    soundRetries: 0, soundRecovered: 0, soundGaveUp: 0,
    streamReloads: 0, streamRecovered: 0, streamGaveUp: 0,
    ambientRetries: 0,
    imgRetries: 0, imgRecovered: 0, imgGaveUp: 0,
    textureRetries: 0, textureRecovered: 0, textureGaveUp: 0,
    socketPings: 0, socketMisses: 0, socketReconnects: 0, socketReloads: 0,
    errors: 0
  };

  // Логи без спама: одно сообщение на ключ события
  const logged = new Set();
  function log(key, ...args) {
    try {
      if (key) {
        if (logged.has(key)) return;
        if (logged.size > 500) logged.clear();
        logged.add(key);
      }
      console.info(TAG, ...args);
    } catch (e) { /* ignore */ }
  }
  function warn(key, ...args) {
    try {
      if (key) {
        if (logged.has(key)) return;
        if (logged.size > 500) logged.clear();
        logged.add(key);
      }
      console.warn(TAG, ...args);
    } catch (e) { /* ignore */ }
  }
  function guard(name, fn) {
    return function (...args) {
      try {
        return fn.apply(this, args);
      } catch (err) {
        stats.errors++;
        warn("err:" + name + ":" + (err && err.message), "ошибка в", name, err);
      }
    };
  }

  // Это страница Foundry? (foundry.mjs создаёт глобальные foundry/CONST)
  const isFoundry = () => !!(window.foundry && window.CONST && window.foundry.utils);

  /* ------------------------------------------------------------------ */
  /*  URL-помощники: fc-retry                                           */
  /* ------------------------------------------------------------------ */

  function sameOrigin(src) {
    try {
      return new URL(src, location.href).origin === location.origin;
    } catch (e) {
      return false;
    }
  }
  // Убрать старый fc-retry, сохранив остальные параметры как есть (без перекодирования)
  function stripRetry(src) {
    const hashAt = src.indexOf("#");
    const hash = hashAt >= 0 ? src.slice(hashAt) : "";
    let s = hashAt >= 0 ? src.slice(0, hashAt) : src;
    const q = s.indexOf("?");
    if (q < 0) return s + hash;
    const path = s.slice(0, q);
    const parts = s.slice(q + 1).split("&").filter(p => p && !/^fc-retry(=|$)/.test(p));
    return path + (parts.length ? "?" + parts.join("&") : "") + hash;
  }
  function withRetry(src, n) {
    const base = stripRetry(src);
    const hashAt = base.indexOf("#");
    const hash = hashAt >= 0 ? base.slice(hashAt) : "";
    const s = hashAt >= 0 ? base.slice(0, hashAt) : base;
    return s + (s.includes("?") ? "&" : "?") + "fc-retry=" + n + hash;
  }

  /* ------------------------------------------------------------------ */
  /*  2. Картинки <img>: повтор с fc-retry                              */
  /* ------------------------------------------------------------------ */

  const imgState = new WeakMap(); // img -> {base, n}

  const onImgError = guard("imgError", ev => {
    const img = ev.target;
    if (!img || img.tagName !== "IMG") return;
    if (!isFoundry()) return;
    if (img.srcset) return; // браузер сам выбирает источник
    const src = img.src;
    if (!src || /^(data|blob):/i.test(src)) return;
    if (!sameOrigin(src)) return;
    const base = stripRetry(src);
    let st = imgState.get(img);
    if (!st || st.base !== base) {
      st = { base, n: 0 };
      imgState.set(img, st);
    }
    if (st.n >= config.imgDelays.length) {
      stats.imgGaveUp++;
      warn("img-giveup:" + base, "картинка не загрузилась после повторов:", base);
      return;
    }
    const n = ++st.n;
    stats.imgRetries++;
    setTimeout(guard("imgRetry", () => {
      // картинку убрали из DOM или ей уже сменили src (например, на заглушку Foundry)
      if (!img.isConnected || img.src !== src) return;
      img.src = withRetry(base, n);
    }), config.imgDelays[n - 1]);
  });

  const onImgLoad = guard("imgLoad", ev => {
    const img = ev.target;
    if (!img || img.tagName !== "IMG") return;
    const st = imgState.get(img);
    if (!st || !st.n) return;
    if (stripRetry(img.src) !== st.base) return;
    stats.imgRecovered++;
    imgState.delete(img);
  });

  try {
    // error/load у <img> не всплывают — ловим в фазе capture
    document.addEventListener("error", onImgError, true);
    document.addEventListener("load", onImgLoad, true);
  } catch (e) { /* ignore */ }

  /* ------------------------------------------------------------------ */
  /*  3. Текстуры канваса: мягкий повтор поверх TextureLoader           */
  /* ------------------------------------------------------------------ */
  // loader.mjs#loadTexture: для same-origin getCacheBustURL() возвращает false, поэтому
  // повтора нет вовсе — первая же ошибка даёт null (токен -> заглушка, тайл -> hazard).

  const sleep = ms => new Promise(r => setTimeout(r, ms));
  const validAsset = a => !!(a && (a.baseTexture ? a.baseTexture.valid : a.valid));

  function patchTextureLoader() {
    const TL = window.foundry?.canvas?.TextureLoader;
    const loader = TL?.loader;
    if (!loader || typeof loader.loadTexture !== "function" || loader.loadTexture.__fcPatched) return;
    const orig = loader.loadTexture;
    const wrapped = async function (src, ...rest) {
      let result, error;
      try {
        result = await orig.call(this, src, ...rest);
      } catch (err) {
        error = err;
      }
      if (validAsset(result)) return result;
      // повторяем только обычные пути
      if (typeof src !== "string" || !src || src[0] === "#" || /^(data|blob):/i.test(src)) {
        if (error) throw error;
        return result;
      }
      for (let i = 0; i < config.textureDelays.length; i++) {
        try {
          // файла нет на сервере — повторять бессмысленно
          if (sameOrigin(src) && typeof fetch === "function") {
            const head = await fetch(src, { method: "HEAD", cache: "no-store" }).catch(() => null);
            if (head && [400, 403, 404, 410].includes(head.status)) break;
          }
        } catch (e) { /* ignore */ }
        await sleep(config.textureDelays[i]);
        stats.textureRetries++;
        try {
          const r = await orig.call(this, src, ...rest);
          if (validAsset(r)) {
            stats.textureRecovered++;
            log("tex-ok:" + src, "текстура загружена повтором:", src);
            return r;
          }
        } catch (err) {
          error = err;
        }
      }
      stats.textureGaveUp++;
      if (error) throw error;
      return result;
    };
    wrapped.__fcPatched = true;
    loader.loadTexture = wrapped;
    log("tex-patch", "повтор текстур включён");
  }

  /* ------------------------------------------------------------------ */
  /*  1. Звук                                                           */
  /* ------------------------------------------------------------------ */

  // Состояния Sound (client/audio/sound.mjs: Sound.STATES)
  const ST = { FAILED: -1, NONE: 0, LOADING: 1, LOADED: 2, STARTING: 3, PLAYING: 4, PAUSED: 5, STOPPING: 6, STOPPED: 7 };

  const retryState = new Map();  // ключ источника -> {attempts, nextAt, busy}
  const psTrack = new WeakMap();  // PlaylistSound -> {wantSince, badSince, badState, lastPos, lastWall, okSince}
  const streamState = new WeakMap(); // Sound -> {el, lastTime, progressAt, pausedSince, attempts, nextAt, reloading}
  const ambientTrack = new Map(); // src -> {badSince}

  function retryDelayMs(attempts) {
    const d = config.audioRetryDelays;
    return (d[Math.min(attempts, d.length - 1)] ?? 60) * 1000;
  }
  // Можно ли сейчас делать попытку для ключа (с нарастающей паузой)
  function canAttempt(key, detectedAt) {
    let r = retryState.get(key);
    if (!r) {
      r = { attempts: 0, nextAt: detectedAt + retryDelayMs(0), busy: false, gaveUp: false };
      retryState.set(key, r);
    }
    if (r.busy || r.gaveUp) return null;
    if (r.attempts >= config.audioMaxAttempts) {
      r.gaveUp = true;
      stats.soundGaveUp++;
      warn("giveup:" + key, "звук не удалось восстановить, попыток:", r.attempts, key);
      return null;
    }
    if (now() < r.nextAt) return null;
    return r;
  }
  function markAttempt(r) {
    r.attempts++;
    r.nextAt = now() + retryDelayMs(r.attempts);
  }
  function markSuccess(key) {
    const r = retryState.get(key);
    if (!r) return;
    retryState.delete(key);
    if (r.attempts > 0) {
      stats.soundRecovered++;
      log(null, "звук восстановлен:", key);
    }
  }

  // Брошенный старый Sound не должен «ожить» позже: если его зависшая загрузка всё-таки
  // завершится, load() вызовет play() по autoplay — делаем его FAILED сразу после "load".
  function abandonSound(sound) {
    if (!sound) return;
    try {
      if (sound._state === ST.LOADING || sound._state === ST.NONE) {
        sound.addEventListener("load", () => {
          try {
            sound._state = ST.FAILED;
            if (sound.element) {
              sound.element.onended = undefined;
              sound.element.pause();
              sound.element.removeAttribute("src");
            }
          } catch (e) { /* ignore */ }
        }, { once: true });
      }
      if (sound.playing) sound.stop({ volume: 0 })?.catch?.(() => {});
    } catch (e) { /* ignore */ }
  }

  function psKey(ps) {
    return "ps:" + (ps.uuid || ps.id) + ":" + ps.path;
  }

  // Примерная позиция, с которой продолжить
  function estimateOffset(ps, tr, duration) {
    let est;
    if (tr && Number.isFinite(tr.lastPos) && tr.lastWall) est = tr.lastPos + (now() - tr.lastWall) / 1000;
    else est = (ps.pausedTime || 0) + (tr?.wantSince ? (now() - tr.wantSince) / 1000 : 0);
    if (!Number.isFinite(est) || est < 0) est = 0;
    if (Number.isFinite(duration) && duration > 0) {
      if (ps.repeat) est %= duration;
      else if (est > duration - 2) est = 0;
    }
    return est;
  }

  // Пересоздать звук PlaylistSound тем же путём, что Foundry (playlist.mjs#_onUpdate при смене
  // channel: s.sound = s._createSound(); s.sync()), но со своим offset, как в PlaylistSound#sync.
  async function recreatePlaylistSound(ps, key, r, reason) {
    r.busy = true;
    markAttempt(r);
    stats.soundRetries++;
    log("ps-retry:" + key + ":" + r.attempts, "повтор звука", `(${reason}, попытка ${r.attempts}):`, ps.name || ps.path);
    try {
      const tr = psTrack.get(ps);
      const old = ps.sound;
      try { ps._cancelFadeOut?.(); } catch (e) { /* ignore */ }
      abandonSound(old);
      const sound = ps._createSound();
      ps.sound = sound;
      if (!sound) return;
      await sound.load();
      // за время загрузки трек могли остановить или заменить
      if (ps.sound !== sound || !ps.playing) {
        if (sound.playing) sound.stop({ volume: 0 })?.catch?.(() => {});
        return;
      }
      if (sound.failed || sound.playing) return; // failed -> следующая попытка по таймеру
      const offset = estimateOffset(ps, tr, sound.duration);
      await sound.play({ loop: ps.repeat, volume: ps.volume, fade: ps.fadeDuration, offset });
    } catch (err) {
      warn("ps-err:" + key + ":" + r.attempts, "ошибка повтора звука", err);
    } finally {
      r.busy = false;
    }
  }

  // Проверка одного PlaylistSound
  function checkPlaylistSound(ps) {
    const t = now();
    let tr = psTrack.get(ps);
    if (!ps.playing) {
      if (tr) psTrack.delete(ps);
      return;
    }
    if (!tr) {
      tr = { wantSince: t, badSince: 0, badState: null, lastPos: NaN, lastWall: 0, okSince: 0 };
      psTrack.set(ps, tr);
    }
    const key = psKey(ps);
    const sound = ps.sound;
    const state = sound ? sound._state : "none";

    // Играет: запоминаем позицию, после healthyMs считаем успехом
    if (sound && state === ST.PLAYING) {
      tr.badSince = 0;
      tr.badState = null;
      const el = sound.element;
      const pos = el && !sound.isBuffer ? el.currentTime : sound.currentTime;
      const ss = streamState.get(sound);
      const streamOk = !ss || !ss.bad;
      if (Number.isFinite(pos) && streamOk) {
        tr.lastPos = pos;
        tr.lastWall = t;
      }
      if (streamOk) {
        if (!tr.okSince) tr.okSince = t;
        if (t - tr.okSince >= config.healthyMs) markSuccess(key);
      }
      return;
    }
    tr.okSince = 0;

    // Плохие состояния
    let threshold = null;
    if (!sound) threshold = config.notStartedMs;
    else if (state === ST.FAILED) threshold = 0;
    else if (state === ST.LOADING) threshold = config.loadingStuckMs;
    else if (state === ST.NONE || state === ST.LOADED || state === ST.STARTING) threshold = config.notStartedMs;
    // STOPPED/STOPPING/PAUSED не трогаем: трек мог штатно закончиться, ГМ сейчас переключит
    if (threshold === null) {
      tr.badSince = 0;
      tr.badState = null;
      return;
    }
    if (tr.badState !== state || !tr.badSince) {
      tr.badState = state;
      tr.badSince = t;
    }
    if (t - tr.badSince < threshold) return;
    const r = canAttempt(key, tr.badSince + threshold);
    if (!r) return;

    // LOADED/NONE: сначала штатный sync() — он сам вызовет load({autoplay})
    if (sound && (state === ST.LOADED || state === ST.NONE) && r.attempts === 0) {
      markAttempt(r);
      stats.soundRetries++;
      log("ps-sync:" + key, "звук загружен, но не играет — повторный sync():", ps.name || ps.path);
      tr.badSince = t;
      ps.sync();
      return;
    }
    const reason = state === ST.FAILED ? "failed" : (state === "none" ? "нет Sound" : "завис в состоянии " + state);
    recreatePlaylistSound(ps, key, r, reason);
  }

  // Звуки окружения: AmbientSound#sync не перезагружает упавший singleton-звук
  // (requireLoad = !sound.loaded && !sound._manager — после первой попытки _manager уже задан)
  function checkAmbientSounds() {
    const layer = window.canvas?.ready ? window.canvas.sounds : null;
    if (!layer?.placeables?.length) return;
    const t = now();
    const bad = new Map(); // src -> [объекты]
    for (const obj of layer.placeables) {
      const s = obj.sound;
      if (!s) continue;
      const src = s.src;
      const isBad = s.failed || (s._state === ST.LOADING);
      if (!isBad) {
        if (s._state === ST.PLAYING) {
          const key = "amb:" + src;
          ambientTrack.delete(src);
          const r = retryState.get(key);
          if (r && !r.okSince) r.okSince = t;
          if (r && t - r.okSince >= config.healthyMs) markSuccess(key);
        }
        continue;
      }
      if (!obj.isAudible) continue;
      if (!bad.has(src)) bad.set(src, { sound: s, objs: [] });
      bad.get(src).objs.push(obj);
    }
    for (const [src, info] of bad) {
      let at = ambientTrack.get(src);
      const st = info.sound._state;
      if (!at || at.state !== st) {
        at = { badSince: t, state: st };
        ambientTrack.set(src, at);
      }
      const threshold = st === ST.FAILED ? 0 : config.loadingStuckMs;
      if (t - at.badSince < threshold) continue;
      const key = "amb:" + src;
      const r = canAttempt(key, at.badSince + threshold);
      if (!r) continue;
      markAttempt(r);
      r.okSince = 0;
      stats.soundRetries++;
      stats.ambientRetries++;
      log("amb-retry:" + key + ":" + r.attempts, "повтор звука окружения, попытка", r.attempts + ":", src);
      abandonSound(info.sound);
      try {
        // убрать упавший singleton из кэша AudioHelper#sounds, чтобы create() дал новый
        const ref = game.audio.sounds?.get(src);
        if (ref && ref.deref?.() === info.sound) game.audio.sounds.delete(src);
      } catch (e) { /* ignore */ }
      for (const obj of layer.placeables) {
        if (obj.sound === info.sound) {
          if (obj.sound._manager === obj) obj.sound._manager = null;
          obj.sound = null;
        }
      }
      ambientTrack.delete(src);
      try { layer.refresh(); } catch (e) { /* ignore */ }
    }
  }

  // Потоковые треки (> 10 мин, HTMLAudioElement): перезагрузка источника на месте.
  // MediaElementAudioSourceNode привязан к элементу, поэтому gain/fade/громкость сохраняются.
  function watchElement(sound, el) {
    let ss = streamState.get(sound);
    if (ss && ss.el === el) return ss;
    ss = { el, lastTime: el.currentTime, progressAt: now(), pausedSince: 0, errorAt: 0, attempts: 0, nextAt: 0, reloading: false, bad: false };
    streamState.set(sound, ss);
    const onErr = () => { if (sound.element === el && !ss.reloading) ss.errorAt = now(); };
    el.addEventListener("error", onErr);
    return ss;
  }

  function reloadStream(sound, ss, reason) {
    const el = ss.el;
    const pos = Number.isFinite(ss.lastTime) ? ss.lastTime : el.currentTime || 0;
    ss.attempts++;
    ss.nextAt = now() + (ss.attempts === 1 ? 0 : retryDelayMs(ss.attempts - 1));
    ss.reloading = true;
    ss.errorAt = 0;
    stats.streamReloads++;
    log("stream:" + sound.src + ":" + ss.attempts, "перезагрузка потока", `(${reason}, попытка ${ss.attempts}, позиция ${Math.round(pos)} с):`, sound.src);
    const src = sameOrigin(sound.src) ? withRetry(sound.src, ss.attempts) : sound.src;
    const onMeta = () => {
      try {
        if (sound.element !== el || sound._state !== ST.PLAYING) return;
        const dur = el.duration;
        el.currentTime = Number.isFinite(dur) && dur > 1 ? Math.min(pos, dur - 1) : pos;
        const p = el.play();
        p?.catch?.(() => {});
      } catch (e) { /* ignore */ }
      finally {
        ss.reloading = false;
        ss.progressAt = now();
        ss.lastTime = el.currentTime;
      }
    };
    el.addEventListener("loadedmetadata", onMeta, { once: true });
    // если метаданные так и не пришли — снимаем флаг, следующая попытка по таймеру
    setTimeout(() => { if (ss.reloading) { ss.reloading = false; ss.progressAt = now(); } }, config.streamStallMs);
    el.src = src;
    el.load?.();
  }

  function checkStreams() {
    const playing = game.audio?.playing;
    if (!playing?.values) return;
    const t = now();
    for (const sound of playing.values()) {
      const el = sound?.element;
      if (!el || sound.isBuffer || sound._state !== ST.PLAYING) continue;
      if (!el.getAttribute?.("src") && !el.src) continue;
      const ss = watchElement(sound, el);
      if (ss.reloading) continue;
      const ct = el.currentTime;
      if (Number.isFinite(ct) && ct !== ss.lastTime && !el.paused) {
        ss.lastTime = ct;
        ss.progressAt = t;
        ss.pausedSince = 0;
        if (ss.bad) {
          ss.bad = false;
          if (ss.attempts) stats.streamRecovered++;
        }
        // играет без проблем healthyMs — сбрасываем счётчик попыток
        if (!ss.okSince) ss.okSince = t;
        if (ss.attempts && t - ss.okSince >= config.healthyMs) {
          ss.attempts = 0;
          ss.gaveUp = false;
        }
        continue;
      }
      ss.okSince = 0;
      if (el.ended) continue;
      let reason = null;
      if (ss.errorAt || el.error) reason = "error";
      else if (el.paused) {
        if (!ss.pausedSince) ss.pausedSince = t;
        if (t - ss.pausedSince >= config.streamPausedMs) reason = "пауза";
      }
      else if (t - ss.progressAt >= config.streamStallMs) reason = "stalled";
      if (!reason) continue;
      ss.bad = true;
      if (game.audio.locked) continue;
      if (ss.attempts >= config.audioMaxAttempts) {
        if (!ss.gaveUp) {
          ss.gaveUp = true;
          stats.streamGaveUp++;
          warn("stream-giveup:" + sound.src, "поток не удалось восстановить:", sound.src);
        }
        continue;
      }
      if (t < ss.nextAt) continue;
      // просто пауза без ошибки (например, автоплей заблокирован) — сначала play()
      if (reason === "пауза" && !el.error && !ss.triedPlay) {
        ss.triedPlay = true;
        ss.pausedSince = t;
        el.play()?.catch?.(() => {});
        continue;
      }
      ss.triedPlay = false;
      reloadStream(sound, ss, reason);
    }
  }

  const audioTick = guard("audioTick", () => {
    const g = window.game;
    if (!g?.ready || !g.audio) return;
    if (g.audio.locked) return; // ждём первого жеста (AudioHelper#unlock)
    if (g.playlists) {
      for (const playlist of g.playlists) {
        for (const ps of playlist.sounds) {
          try {
            checkPlaylistSound(ps);
          } catch (err) {
            stats.errors++;
            warn("ps-check:" + (err && err.message), "ошибка проверки звука", err);
          }
        }
      }
    }
    try { checkAmbientSounds(); } catch (err) { stats.errors++; warn("amb:" + (err && err.message), err); }
    try { checkStreams(); } catch (err) { stats.errors++; warn("streams:" + (err && err.message), err); }
  });

  /* ------------------------------------------------------------------ */
  /*  4. Сокет: проверка через getWorldStatus                           */
  /* ------------------------------------------------------------------ */
  // Сервер: pingTimeout 600000 — мёртвое соединение заметно только через ~10 мин.
  // game.mjs#connect: reconnection:true, attempts 10, delay 500 мс, query {session}.
  // При "reconnect" Foundry перезагружает страницу, если разрыв длился >= 5 с.

  const sock = {
    misses: 0,
    lastAckAt: 0,
    pingMs: null,
    forcing: false,
    probeSeq: 0,
    timer: null
  };

  function getSocket() {
    const s = window.game?.socket;
    return s && typeof s.emit === "function" ? s : null;
  }

  function probe(fast) {
    const socket = getSocket();
    if (!socket || sock.forcing) return;
    if (!socket.connected) {
      sock.pingMs = null;
      updateHud();
      return; // штатный реконнект socket.io уже работает
    }
    if (typeof navigator !== "undefined" && navigator.onLine === false) return;
    const seq = ++sock.probeSeq;
    const sentAt = now();
    let acked = false;
    stats.socketPings++;
    socket.emit("getWorldStatus", () => {
      acked = true;
      sock.misses = 0; // даже запоздалый ответ означает, что соединение живо
      sock.lastAckAt = now();
      sock.pingMs = Math.max(1, sock.lastAckAt - sentAt);
      updateHud();
    });
    setTimeout(guard("ackTimeout", () => {
      if (acked || sock.forcing) return;
      if (seq !== sock.probeSeq && !fast) return; // уже была более свежая проверка
      sock.misses++;
      stats.socketMisses++;
      sock.pingMs = null;
      updateHud();
      log(null, `нет ответа сервера за ${config.socketAckTimeoutMs / 1000} с (${sock.misses} подряд)`);
      if (fast || sock.misses >= config.socketMaxMisses) forceReconnect("нет ack");
    }), config.socketAckTimeoutMs);
  }

  function forceReconnect(reason) {
    const socket = getSocket();
    const mgr = socket?.io;
    const engine = mgr?.engine;
    if (!socket || !mgr || !engine || sock.forcing) return;
    sock.forcing = true;
    const deadSince = sock.lastAckAt || now();
    stats.socketReconnects++;
    warn(null, `принудительное переподключение сокета (${reason})`);
    // После штатного переподключения socket.io снова пришлёт "session" (sessionId тот же из query)
    socket.once("connect", guard("reconnected", () => {
      sock.forcing = false;
      sock.misses = 0;
      sock.lastAckAt = now();
      log(null, "сокет переподключён");
      // События за время «мёртвого» соединения потеряны: делаем то же, что Foundry при разрыве >= 5 с
      if (config.reloadAfterDeadReconnect && (now() - deadSince) >= 5000) {
        stats.socketReloads++;
        warn(null, "соединение было мёртвым дольше 5 с — перезагрузка страницы для синхронизации");
        (window.foundry?.utils?.debouncedReload || (() => location.reload()))();
      }
    }));
    // Закрываем транспорт engine.io: Manager#onclose -> reconnect() (skipReconnect = false)
    try { engine.close(); } catch (e) { /* ignore */ }
    // engine.close() ждёт "drain", если в буфере есть пакеты — подстраховка
    setTimeout(guard("forceClose", () => {
      if (mgr.engine === engine && socket.connected) {
        try { engine._onClose?.("transport close"); } catch (e) { /* ignore */ }
      }
    }), 2000);
    // если за минуту так и не подключились — снимаем флаг (Foundry сам решит: /no после 10 попыток)
    setTimeout(() => { if (sock.forcing && !socket.connected) sock.forcing = false; }, 60000);
  }

  const onNetworkBack = guard("networkBack", ev => {
    if (ev?.type === "visibilitychange" && document.hidden) return;
    const socket = getSocket();
    if (!socket || sock.forcing) return;
    if (!socket.connected) {
      // соединение закрыто и socket.io не переподключается — запускаем штатно
      if (socket.io && !socket.io._reconnecting && socket.io._readyState !== "opening") {
        log(null, "сокет отключён — переподключение");
        socket.connect();
      }
      return;
    }
    probe(ev?.type === "online"); // после смены сети одного пропуска достаточно
  });

  function startSocketWatchdog() {
    if (sock.timer || !getSocket()) return;
    sock.lastAckAt = now();
    sock.timer = setInterval(guard("probe", () => probe(false)), config.socketPingMs);
    window.addEventListener("online", onNetworkBack);
    document.addEventListener("visibilitychange", onNetworkBack);
    log("sock-start", "контроль сокета включён");
  }

  /* ------------------------------------------------------------------ */
  /*  5. Мини-панель диагностики (пинг, спасённые файлы, починка звука) */
  /* ------------------------------------------------------------------ */

  let hud = null;

  function repairAudioNow() {
    try {
      retryState.clear();
      ambientTrack.clear();
      const playing = window.game?.audio?.playing;
      if (playing?.values) {
        for (const s of playing.values()) {
          const ss = streamState.get(s);
          if (ss) {
            ss.attempts = 0;
            ss.gaveUp = false;
            ss.nextAt = 0;
          }
        }
      }
      audioTick();
      if (hud?.msg) {
        hud.msg.textContent = "Проверка звука запущена";
        setTimeout(() => { if (hud?.msg) hud.msg.textContent = ""; }, 2500);
      }
    } catch (e) { /* ignore */ }
  }

  function updateHud() {
    if (!hud) return;
    try {
      const socket = getSocket();
      const connected = !!(socket && socket.connected);
      const ms = sock.pingMs;
      let color = "#9097a5";
      let label = "…";
      if (!connected || sock.forcing) {
        color = "#e05a52";
        label = sock.forcing ? "переподкл…" : "нет связи";
      } else if (ms != null) {
        label = ms + " мс";
        color = ms < 90 ? "#5fb37a" : ms < 220 ? "#e0b84f" : "#e05a52";
      } else {
        color = "#5fb37a";
        label = "онлайн";
      }
      hud.dot.style.background = color;
      hud.pillText.textContent = label;
      if (hud.open) {
        const saved = stats.soundRecovered + stats.streamRecovered + stats.imgRecovered + stats.textureRecovered;
        hud.info.textContent =
          `Пинг: ${label} · Спасено: ${saved} (звук ${stats.soundRecovered + stats.streamRecovered}, картинки ${stats.imgRecovered + stats.textureRecovered})`;
      }
    } catch (e) { /* ignore */ }
  }

  function mountHud() {
    if (hud || !document.body) return;
    try {
      const host = document.createElement("div");
      host.id = "fc-diag-hud";
      host.style.cssText = "position:fixed;right:320px;bottom:10px;z-index:99999;font-family:'Segoe UI',system-ui,sans-serif;user-select:none;";
      const shadow = host.attachShadow({ mode: "open" });
      shadow.innerHTML = `
        <style>
          .wrap { display:flex; flex-direction:column; align-items:flex-end; gap:6px; }
          .pill {
            display:inline-flex; align-items:center; gap:6px;
            background:rgba(21,23,28,.86); color:#e4e6eb; border:1px solid rgba(255,255,255,.14);
            border-radius:99px; padding:4px 10px; font-size:12px; cursor:pointer;
            backdrop-filter:blur(6px); box-shadow:0 2px 10px rgba(0,0,0,.35);
          }
          .pill:hover { border-color:#d08a3c; }
          .dot { width:8px; height:8px; border-radius:50%; background:#9097a5; flex:none; }
          .panel {
            display:none; background:rgba(21,23,28,.94); color:#e4e6eb;
            border:1px solid rgba(255,255,255,.16); border-radius:8px; padding:10px 12px;
            min-width:255px; font-size:12.5px; box-shadow:0 6px 24px rgba(0,0,0,.5);
          }
          .panel.open { display:block; }
          .title { font-weight:600; margin-bottom:6px; display:flex; justify-content:space-between; color:#e09b4d; }
          .info { color:#c3c7d1; margin-bottom:8px; line-height:1.35; }
          .btns { display:flex; gap:6px; flex-wrap:wrap; }
          button {
            background:#262a33; color:#e4e6eb; border:1px solid #3c4252; border-radius:5px;
            padding:4px 8px; font:inherit; font-size:12px; cursor:pointer;
          }
          button:hover { border-color:#d08a3c; background:#2f3440; }
          .msg { color:#5fb37a; font-size:11.5px; margin-top:6px; min-height:14px; }
          .hint { color:#9097a5; font-size:11px; font-weight:400; }
        </style>
        <div class="wrap">
          <div class="panel" id="p">
            <div class="title"><span>Foundry Client</span><span class="hint">F9 — скрыть</span></div>
            <div class="info" id="i">—</div>
            <div class="btns">
              <button id="b-snd" type="button">Починить звук</button>
              <button id="b-ping" type="button">Пинг</button>
              <button id="b-rel" type="button">Перезагрузить</button>
            </div>
            <div class="msg" id="m"></div>
          </div>
          <div class="pill" id="pill" title="Диагностика Foundry Client (F9)">
            <span class="dot" id="d"></span><span id="pt">…</span>
          </div>
        </div>
      `;
      document.body.appendChild(host);
      const panel = shadow.getElementById("p");
      const pill = shadow.getElementById("pill");
      hud = {
        host,
        panel,
        dot: shadow.getElementById("d"),
        pillText: shadow.getElementById("pt"),
        info: shadow.getElementById("i"),
        msg: shadow.getElementById("m"),
        open: false,
        hidden: false
      };
      const togglePanel = () => {
        hud.open = !hud.open;
        hud.panel.classList.toggle("open", hud.open);
        updateHud();
      };
      pill.addEventListener("click", togglePanel);
      shadow.getElementById("b-snd").addEventListener("click", repairAudioNow);
      shadow.getElementById("b-ping").addEventListener("click", () => { probe(false); });
      shadow.getElementById("b-rel").addEventListener("click", () => { location.reload(); });
      window.addEventListener("keydown", (ev) => {
        if (ev.key === "F9" && !ev.ctrlKey && !ev.altKey && !ev.shiftKey) {
          ev.preventDefault();
          hud.hidden = !hud.hidden;
          hud.host.style.display = hud.hidden ? "none" : "";
        }
      });
      updateHud();
    } catch (e) { /* ignore */ }
  }

  /* ------------------------------------------------------------------ */
  /*  Запуск                                                            */
  /* ------------------------------------------------------------------ */

  let audioTimer = null;
  const onReady = guard("ready", () => {
    if (window.game?.view !== "game") return;
    if (!audioTimer) audioTimer = setInterval(audioTick, config.audioTickMs);
    startSocketWatchdog();
    mountHud();
    setTimeout(guard("firstProbe", () => probe(false)), 2000);
    setInterval(updateHud, 4000);
    log("ready", "исправления активны");
  });

  let frameworkDone = false;
  const onFramework = guard("framework", () => {
    if (frameworkDone || !isFoundry()) return;
    frameworkDone = true;
    patchTextureLoader();
    const H = window.Hooks;
    if (window.game?.ready) onReady();
    else if (H?.once) H.once("ready", onReady);
  });

  try {
    window.addEventListener("FoundryFrameworkLoaded", onFramework, { once: true });
    // скрипт вставлен поздно (например, из консоли) — фреймворк уже загружен
    if (isFoundry()) onFramework();
  } catch (e) { /* ignore */ }

  try {
    window.fcFixes = {
      version: 1,
      stats,
      config,
      // ручные проверки из консоли
      checkAudio: () => audioTick(),
      repairAudio: () => repairAudioNow(),
      probeSocket: () => probe(false),
      _internals: { stripRetry, withRetry, retryState, forceReconnect }
    };
  } catch (e) { /* ignore */ }
})();
