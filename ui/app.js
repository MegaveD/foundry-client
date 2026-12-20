// Интерфейс Foundry Client. Без сборщика: API Tauri берётся из window.__TAURI__.
'use strict';

const T = window.__TAURI__;
const invoke = T.core.invoke;
const listen = T.event.listen;
const dialog = T.dialog;

const $ = (id) => document.getElementById(id);
const show = (node, on = true) => node.classList.toggle('hidden', !on);

// ---------- Общие помощники ----------

function el(tag, attrs = {}, ...children) {
  const n = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (k === 'class') n.className = v;
    else if (k.startsWith('on')) n.addEventListener(k.slice(2), v);
    else if (v === true) n.setAttribute(k, '');
    else if (v !== false && v != null) n.setAttribute(k, v);
  }
  for (const c of children) if (c != null) n.append(c);
  return n;
}

const mb = (b) => (b / 1048576).toFixed(b >= 100 * 1048576 ? 0 : 1);
function size(b) {
  if (b >= 1e9) return (b / 1073741824).toFixed(2) + ' ГБ';
  if (b >= 1048576) return mb(b) + ' МБ';
  if (b >= 1024) return (b / 1024).toFixed(0) + ' КБ';
  return b + ' Б';
}
const num = (n) => Number(n || 0).toLocaleString('ru-RU');

let toastTimer;
function toast(text, isError = false) {
  const t = $('toast');
  t.textContent = text;
  t.classList.toggle('err', isError);
  show(t);
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => show(t, false), isError ? 7000 : 3000);
}

async function ask(text, okLabel) {
  return dialog.ask(text, { title: 'Подтверждение', kind: 'warning', okLabel, cancelLabel: 'Отмена' });
}

// Выполнить команду; ошибку показать во всплывающем сообщении.
async function call(cmd, args, quiet) {
  try {
    return await invoke(cmd, args);
  } catch (e) {
    if (!quiet) toast(String(e), true);
    throw e;
  }
}

async function copyText(text) {
  try {
    await navigator.clipboard.writeText(text);
  } catch {
    const ta = el('textarea', {}, text);
    document.body.append(ta);
    ta.select();
    document.execCommand('copy');
    ta.remove();
  }
  toast('Скопировано: ' + text);
}

// ---------- Состояние ----------

const S = {
  config: null,
  status: { game_server: null, proxies: [], prefetching: [] },
  foundry: { running: false, stopping: false, pid: null, port: 0 },
  tunnel: { running: false, kind: 'tuna', pid: null, public_url: null },
  modules: [],
  updates: {},
  modulesBusy: false,
  mediaBusy: false,
  appUpdate: null,
  editingId: null,
};

const selected = () => S.config?.servers.find((s) => s.id === S.config.selected_server) || null;
const proxyOf = (id) => S.status.proxies.find((p) => p.server_id === id);
const isConnected = (id) => S.status.game_server === id || !!proxyOf(id);
const isPrefetching = (id) => S.status.prefetching.includes(id);
const foundryActive = () => S.foundry.running || S.foundry.stopping;

// ---------- Вкладки ----------

document.querySelectorAll('.tab').forEach((b) =>
  b.addEventListener('click', () => {
    document.querySelectorAll('.tab').forEach((x) => x.classList.toggle('active', x === b));
    document.querySelectorAll('.tabpage').forEach((p) => p.classList.toggle('active', p.id === 'tab-' + b.dataset.tab));
    if (b.dataset.tab === 'modules' && !S.modulesLoaded) loadModules();
    if (b.dataset.tab === 'master') { loadAddresses(); loadMediaStats(); }
  })
);

// =====================================================================
// Игрок
// =====================================================================

function renderServers() {
  const list = $('server-list');
  list.replaceChildren();
  const servers = S.config.servers;
  show($('server-empty'), servers.length === 0);
  for (const s of servers) {
    const li = el(
      'li',
      { class: s.id === S.config.selected_server ? 'active' : '', onclick: () => selectServer(s.id) },
      el('div', { class: 'nm' }, el('span', {}, s.name), isConnected(s.id) ? el('span', { class: 'dot', title: 'подключён' }) : null),
      el('div', { class: 'addr' }, s.invite_url)
    );
    list.append(li);
  }
  renderServerPanel();
}

async function selectServer(id) {
  S.config.selected_server = id;
  renderServers();
  refreshCache();
  resetPrefetchBox();
  try { await invoke('select_server', { id }); } catch { /* не критично */ }
}

function renderServerPanel() {
  const s = selected();
  show($('server-none'), !s);
  show($('server-panel'), !!s);
  if (!s) return;
  $('srv-name').textContent = s.name;
  $('srv-link').textContent = s.invite_url;
  invoke('check_invite', { url: s.invite_url })
    .then((inv) => { show($('srv-radmin'), inv.radmin); show($('srv-error'), false); })
    .catch((e) => { show($('srv-radmin'), false); $('srv-error').textContent = String(e); show($('srv-error')); });

  const connected = isConnected(s.id);
  const inGame = S.status.game_server === s.id;
  const busyElsewhere = S.status.game_server && !inGame;
  show($('btn-connect'), !inGame);
  show($('btn-disconnect'), connected);
  $('btn-connect').disabled = !!busyElsewhere;
  $('btn-connect').title = busyElsewhere ? 'Сначала закройте окно игры другого сервера' : '';
  const p = proxyOf(s.id);
  $('conn-status').textContent = inGame
    ? 'Окно игры открыто' + (p ? ' · прокси ' + p.local_origin : '')
    : connected ? 'Прокси запущен' : busyElsewhere ? 'Открыта игра на другом сервере' : 'Не подключён';
  $('conn-status').classList.toggle('ok', connected);
  $('btn-cache-clear').disabled = connected || isPrefetching(s.id);
  $('btn-remove-server').disabled = connected || isPrefetching(s.id);

  const st = p?.stats;
  $('st-hit').textContent = st ? num(st.hits) : '—';
  $('st-reval').textContent = st ? num(st.revalidated) : '—';
  $('st-miss').textContent = st ? num(st.misses) : '—';
  $('st-stale').textContent = st ? num(st.stale_on_error) : '—';
  $('st-mb-cache').textContent = st ? mb(st.bytes_from_cache) : '—';
  $('st-mb-up').textContent = st ? mb(st.bytes_from_upstream) : '—';

  const pf = isPrefetching(s.id);
  $('btn-prefetch').disabled = pf;
  show($('btn-prefetch-cancel'), pf);
}

async function refreshCache() {
  const s = selected();
  if (!s) return;
  try {
    const c = await invoke('cache_info', { id: s.id });
    if (selected()?.id !== s.id) return;
    $('cache-size').textContent = c.files ? `${size(c.bytes)} · ${num(c.files)} файлов` : 'пусто';
  } catch (e) {
    $('cache-size').textContent = String(e);
  }
}

// --- Окно добавления/изменения ---

function openModal(server) {
  S.editingId = server?.id || null;
  $('modal-title').textContent = server ? 'Изменить сервер' : 'Новый сервер';
  $('srv-in-name').value = server?.name || '';
  $('srv-in-url').value = server?.invite_url || '';
  checkModalUrl();
  show($('modal'));
  (server ? $('srv-in-name') : $('srv-in-url')).focus();
}

let checkSeq = 0;
async function checkModalUrl() {
  const seq = ++checkSeq;
  const url = $('srv-in-url').value;
  const out = $('srv-in-check');
  if (!url.trim()) {
    out.className = 'small-text muted';
    out.textContent = 'Подойдёт ссылка из Foundry или просто IP:порт.';
    return;
  }
  try {
    const inv = await invoke('check_invite', { url });
    if (seq !== checkSeq) return;
    out.className = 'small-text ok';
    out.textContent = `Сервер ${inv.origin}, страница ${inv.path}` + (inv.radmin ? ' · Radmin VPN' : '');
  } catch (e) {
    if (seq !== checkSeq) return;
    out.className = 'small-text error';
    out.textContent = String(e);
  }
}

$('srv-in-url').addEventListener('input', checkModalUrl);
$('btn-add-server').addEventListener('click', () => openModal(null));
$('btn-edit-server').addEventListener('click', () => openModal(selected()));
$('modal-cancel').addEventListener('click', () => show($('modal'), false));
$('modal').addEventListener('keydown', (e) => {
  if (e.key === 'Escape') show($('modal'), false);
  if (e.key === 'Enter') $('modal-ok').click();
});
$('modal-ok').addEventListener('click', async () => {
  const name = $('srv-in-name').value;
  const invite_url = $('srv-in-url').value;
  const btn = $('modal-ok');
  btn.disabled = true;
  try {
    if (S.editingId) {
      await call('update_server', { id: S.editingId, name, inviteUrl: invite_url });
    } else {
      const res = await call('add_server', { name, inviteUrl: invite_url });
      if (res?.updated_existing) {
        toast(`Ссылка обновлена для «${res.entry.name}» — кеш сохранён!`);
      }
    }
    show($('modal'), false);
    await loadConfig();
    refreshCache();
  } catch { /* ошибка уже показана */ } finally {
    btn.disabled = false;
  }
});

$('btn-remove-server').addEventListener('click', async () => {
  const s = selected();
  if (!s) return;
  if (!(await ask(`Удалить сервер «${s.name}» и его кеш на диске?`, 'Удалить'))) return;
  try {
    await call('remove_server', { id: s.id });
    await loadConfig();
    refreshCache();
  } catch { /* показано */ }
});

// --- Подключение ---

$('btn-connect').addEventListener('click', async () => {
  const s = selected();
  if (!s) return;
  const b = $('btn-connect');
  b.disabled = true;
  b.textContent = 'Подключение…';
  try {
    await call('connect', { id: s.id });
    await pollPlayer();
  } catch { /* показано */ } finally {
    b.textContent = 'Подключиться';
    b.disabled = false;
    renderServerPanel();
  }
});

$('btn-disconnect').addEventListener('click', async () => {
  const s = selected();
  if (!s) return;
  try { await call('disconnect', { id: s.id }); } catch { /* показано */ }
  setTimeout(pollPlayer, 300);
});

// --- Предзагрузка ---

function resetPrefetchBox() {
  show($('pf-box'), false);
  show($('pf-result'), false);
}

function renderPrefetch(p) {
  show($('pf-box'));
  const total = p.total_bytes || 0;
  const pct = total > 0 ? Math.min(100, (p.done_bytes / total) * 100) : (p.total_files ? (p.done_files / p.total_files) * 100 : 0);
  $('pf-bar').style.width = pct.toFixed(1) + '%';
  $('pf-files').textContent = `Файлы: ${num(p.done_files)} из ${num(p.total_files)}` + (p.skipped_files ? ` (уже были: ${num(p.skipped_files)})` : '');
  $('pf-bytes').textContent = `${mb(p.done_bytes)} из ${mb(total)} МБ`;
  $('pf-errors').textContent = p.errors ? `Ошибок: ${num(p.errors)}` : '';
  $('pf-current').textContent = p.current || '';
}

$('btn-prefetch').addEventListener('click', async () => {
  const s = selected();
  if (!s) return;
  const limit = Math.max(0, Number($('pf-limit').value) || 0);
  show($('pf-result'), false);
  renderPrefetch({ total_files: 0, done_files: 0, total_bytes: 0, done_bytes: 0, current: 'Чтение манифеста…' });
  try {
    await call('start_prefetch', { id: s.id, limitMbps: limit });
    S.status.prefetching.push(s.id);
    renderServerPanel();
  } catch {
    show($('pf-box'), false);
  }
});

$('btn-prefetch-cancel').addEventListener('click', () => {
  const s = selected();
  if (s) invoke('cancel_prefetch', { id: s.id });
});

listen('prefetch-progress', (e) => {
  if (e.payload.server_id === selected()?.id) renderPrefetch(e.payload.progress);
});

listen('prefetch-done', (e) => {
  const d = e.payload;
  S.status.prefetching = S.status.prefetching.filter((x) => x !== d.server_id);
  if (d.server_id !== selected()?.id) return;
  const r = $('pf-result');
  if (d.ok && d.progress) {
    renderPrefetch(d.progress);
    $('pf-current').textContent = '';
    const p = d.progress;
    r.className = p.cancelled ? 'warn' : p.errors ? 'warn' : 'ok';
    r.textContent = p.cancelled
      ? 'Загрузка отменена. Уже скачанное осталось в кеше.'
      : `Готово: ${num(p.done_files)} файлов, ${size(p.total_bytes)}` + (p.errors ? `. Не скачалось: ${num(p.errors)}` : '');
  } else {
    show($('pf-box'), false);
    r.className = 'error';
    r.textContent = d.error || 'Ошибка загрузки';
  }
  show(r);
  renderServerPanel();
  refreshCache();
});

// --- Кеш ---

$('btn-cache-refresh').addEventListener('click', refreshCache);
$('btn-cache-clear').addEventListener('click', async () => {
  const s = selected();
  if (!s) return;
  if (!(await ask(`Очистить кеш сервера «${s.name}»? Файлы придётся скачать заново.`, 'Очистить'))) return;
  try {
    await call('clear_cache', { id: s.id });
    toast('Кеш очищен');
  } catch { /* показано */ }
  refreshCache();
});

listen('game-closed', () => pollPlayer());

async function pollPlayer() {
  try {
    const st = await invoke('player_status');
    const before = JSON.stringify([S.status.game_server, S.status.proxies.map((p) => p.server_id)]);
    S.status = st;
    const after = JSON.stringify([st.game_server, st.proxies.map((p) => p.server_id)]);
    if (before !== after) renderServers();
    else renderServerPanel();
  } catch { /* ignore */ }
}

// =====================================================================
// Мастер
// =====================================================================

function masterForm() {
  return {
    install_dir: $('m-install').value.trim(),
    data_path: $('m-data').value.trim(),
    node_path: $('m-node').value.trim(),
    port: Math.min(65535, Math.max(1, parseInt($('m-port').value, 10) || 30000)),
    world: $('m-world').value,
    share_manifest: $('m-share').checked,
    active_world_only: $('m-active-only').checked,
    host_id: S.config?.master?.host_id || '',
    public_invite_url: $('m-public-url').value.trim(),
    ffmpeg_path: $('m-ffmpeg').value.trim(),
    compress_audio: $('m-comp-audio').checked,
    compress_images: $('m-comp-images').checked,
    audio_bitrate_kbps: Math.min(192, Math.max(32, parseInt($('m-bitrate').value, 10) || 96)),
    webp_quality: Math.min(95, Math.max(50, parseInt($('m-webp-q').value, 10) || 82)),
    tunnel_kind: $('m-tunnel-kind').value || 'tuna',
    tunnel_path: $('m-tunnel-path').value.trim(),
    auto_tunnel: $('m-auto-tunnel').checked,
    auto_backup: $('m-auto-backup').checked,
  };
}

function fillMaster(m) {
  $('m-install').value = m.install_dir || '';
  $('m-data').value = m.data_path || '';
  $('m-node').value = m.node_path || '';
  $('m-port').value = m.port || 30000;
  $('m-share').checked = m.share_manifest !== false;
  $('m-active-only').checked = m.active_world_only !== false;
  $('m-auto-backup').checked = !!m.auto_backup;
  $('m-public-url').value = m.public_invite_url || '';
  $('m-ffmpeg').value = m.ffmpeg_path || '';
  $('m-comp-audio').checked = m.compress_audio !== false;
  $('m-comp-images').checked = m.compress_images !== false;
  $('m-bitrate').value = String(m.audio_bitrate_kbps || 96);
  $('m-webp-q').value = String(m.webp_quality || 82);
  $('m-tunnel-kind').value = m.tunnel_kind === 'cloudflared' ? 'cloudflared' : 'tuna';
  $('m-tunnel-path').value = m.tunnel_path || '';
  $('m-auto-tunnel').checked = !!m.auto_tunnel;
  checkPublicUrl();
  setWorldOptions([], m.world);
}

function setWorldOptions(worlds, current) {
  const sel = $('m-world');
  sel.replaceChildren(el('option', { value: '' }, 'без автозапуска'));
  for (const w of worlds) sel.append(el('option', { value: w.id }, `${w.title} (${w.id}${w.system ? ', ' + w.system : ''})`));
  if (current && !worlds.some((w) => w.id === current)) sel.append(el('option', { value: current }, current));
  sel.value = current || '';
}

let saveTimer;
function saveMasterSoon() {
  clearTimeout(saveTimer);
  saveTimer = setTimeout(async () => {
    const m = masterForm();
    S.config.master = m;
    try { await invoke('save_master_settings', { settings: m }); } catch (e) { toast(String(e), true); }
    renderAddresses();
  }, 400);
}

['m-install', 'm-data', 'm-node', 'm-port', 'm-ffmpeg', 'm-tunnel-path'].forEach((id) => $(id).addEventListener('input', saveMasterSoon));
$('m-public-url').addEventListener('input', () => { checkPublicUrl(); saveMasterSoon(); });
['m-world', 'm-share', 'm-active-only', 'm-auto-backup', 'm-comp-audio', 'm-comp-images', 'm-bitrate', 'm-webp-q', 'm-tunnel-kind', 'm-auto-tunnel'].forEach((id) =>
  $(id).addEventListener('change', saveMasterSoon)
);
$('m-data').addEventListener('change', () => { loadWorlds(true); loadMediaStats(); });
$('m-node').addEventListener('change', checkNode);
$('m-ffmpeg').addEventListener('change', checkFfmpeg);

async function detectMasterPaths(loud) {
  try {
    const d = await invoke('detect_master_paths');
    let changed = false;
    if (d.install_dir && (!$('m-install').value.trim() || loud)) {
      $('m-install').value = d.install_dir;
      changed = true;
    }
    if (d.data_path && (!$('m-data').value.trim() || loud)) {
      $('m-data').value = d.data_path;
      changed = true;
    }
    if (changed) {
      saveMasterSoon();
      loadWorlds(false);
      loadMediaStats();
      if (loud) toast('Папки Foundry найдены');
    } else if (loud) {
      toast('Стандартная установка Foundry не найдена — укажите папки вручную', true);
    }
  } catch (e) {
    if (loud) toast(String(e), true);
  }
}
$('btn-detect-paths').addEventListener('click', () => detectMasterPaths(true));

document.querySelectorAll('[data-browse]').forEach((b) =>
  b.addEventListener('click', async () => {
    const target = $(b.dataset.browse);
    const isNode = b.dataset.browse === 'm-node';
    const isFfmpeg = b.dataset.browse === 'm-ffmpeg';
    const isTunnel = b.dataset.browse === 'm-tunnel-path';
    const picked = await dialog.open(
      isNode
        ? { title: 'Выберите node.exe', multiple: false, directory: false, filters: [{ name: 'node.exe', extensions: ['exe'] }] }
        : isFfmpeg
          ? { title: 'Выберите ffmpeg.exe', multiple: false, directory: false, filters: [{ name: 'ffmpeg.exe', extensions: ['exe'] }] }
          : isTunnel
            ? { title: 'Выберите tuna.exe или cloudflared.exe', multiple: false, directory: false, filters: [{ name: 'Исполняемый файл', extensions: ['exe'] }] }
            : { title: b.dataset.browse === 'm-install' ? 'Папка установки Foundry' : 'Папка данных Foundry', multiple: false, directory: true, defaultPath: target.value || undefined }
    );
    if (!picked) return;
    target.value = typeof picked === 'string' ? picked : picked.path || String(picked);
    saveMasterSoon();
    if (b.dataset.browse === 'm-data') { loadWorlds(true); loadMediaStats(); }
    if (isNode) checkNode();
    if (isFfmpeg) checkFfmpeg();
  })
);

async function checkNode() {
  $('node-version').textContent = 'проверка…';
  show($('node-warning'), false);
  try {
    const n = await invoke('check_node', { nodePath: $('m-node').value.trim() });
    $('node-version').textContent = n.version;
    $('node-version').className = n.ok ? 'ok' : 'warn';
    if (n.warning) { $('node-warning').textContent = n.warning; show($('node-warning')); }
  } catch (e) {
    $('node-version').textContent = 'не найден';
    $('node-version').className = 'warn';
    $('node-warning').textContent = String(e);
    show($('node-warning'));
  }
}
$('btn-node-check').addEventListener('click', checkNode);

async function loadWorlds(loud) {
  const dp = $('m-data').value.trim();
  const current = $('m-world').value || S.config.master.world;
  if (!dp) { setWorldOptions([], current); return; }
  try {
    const worlds = await invoke('list_worlds', { dataPath: dp });
    setWorldOptions(worlds, current);
  } catch (e) {
    setWorldOptions([], current);
    if (loud) toast(String(e), true);
  }
}
$('btn-worlds').addEventListener('click', () => loadWorlds(true));

$('btn-backup').addEventListener('click', async () => {
  const w = $('m-world').value;
  if (!w) { toast('Сначала выберите мир в списке', true); return; }
  const b = $('btn-backup');
  b.disabled = true;
  b.textContent = 'Архивация…';
  try {
    clearTimeout(saveTimer);
    await invoke('save_master_settings', { settings: masterForm() });
    const info = await invoke('backup_world_now', { world: w });
    toast(`Бэкап готов: ${info.file_name} (${size(info.bytes)}, ${num(info.files)} файлов)`);
  } catch (e) {
    toast(String(e), true);
  } finally {
    b.disabled = false;
    b.textContent = 'Бэкап мира';
  }
});

function showMasterError(text) {
  $('master-error').textContent = text || '';
  show($('master-error'), !!text);
}

$('btn-start').addEventListener('click', async () => {
  showMasterError('');
  $('btn-start').disabled = true;
  try {
    clearTimeout(saveTimer);
    await invoke('start_foundry', { settings: masterForm() });
    toast('Сервер Foundry запускается');
  } catch (e) {
    showMasterError(String(e));
  }
  await pollFoundry();
});

$('btn-stop').addEventListener('click', async () => {
  $('btn-stop').disabled = true;
  $('foundry-status').textContent = 'Останавливается…';
  try { await call('stop_foundry'); } catch { /* показано */ }
  await pollFoundry();
});

$('btn-master-game').addEventListener('click', async () => {
  showMasterError('');
  try { await invoke('open_master_game'); } catch (e) { showMasterError(String(e)); }
});

function renderFoundry() {
  const f = S.foundry;
  $('btn-start').disabled = foundryActive();
  $('btn-stop').disabled = !f.running || f.stopping;
  $('btn-master-game').disabled = !f.running || f.stopping;
  const st = $('foundry-status');
  st.textContent = f.stopping ? 'Останавливается…' : f.running ? `Запущен на порту ${f.port} (PID ${f.pid})` : 'Остановлен';
  st.classList.toggle('ok', f.running && !f.stopping);
  show($('foundry-badge'), f.running);
  ['m-install', 'm-data', 'm-node', 'm-port', 'm-world', 'm-share'].forEach((id) => ($(id).disabled = foundryActive()));
  renderModuleLock();
}

async function pollFoundry() {
  try {
    const prev = foundryActive();
    S.foundry = await invoke('foundry_status');
    renderFoundry();
    if (prev !== foundryActive() && S.modulesLoaded) renderModules();
  } catch { /* ignore */ }
}

// --- Лог ---

const LOG_MAX = 2000;
let logLines = [];
function renderLog() {
  const box = $('log');
  box.textContent = logLines.join('\n');
  if ($('log-follow').checked) box.scrollTop = box.scrollHeight;
}
let logPending = false;
function addLog(line) {
  logLines.push(line);
  if (logLines.length > LOG_MAX) logLines.splice(0, logLines.length - LOG_MAX);
  if (!logPending) {
    logPending = true;
    requestAnimationFrame(() => { logPending = false; renderLog(); });
  }
}
listen('foundry-log', (e) => addLog(e.payload));
$('btn-log-clear').addEventListener('click', async () => {
  logLines = [];
  renderLog();
  try { await invoke('clear_foundry_log'); } catch { /* ignore */ }
});

// --- Манифест ---

function showManifest(info) {
  const r = $('manifest-result');
  if (info.ok) {
    r.textContent = `${num(info.files)} файлов, ${(info.bytes / 1073741824).toFixed(2)} ГБ`;
    r.className = 'status ok';
  } else {
    r.textContent = info.error || 'Ошибка';
    r.className = 'status error';
  }
}
$('btn-manifest').addEventListener('click', async () => {
  const b = $('btn-manifest');
  b.disabled = true;
  $('manifest-result').textContent = 'Строится…';
  $('manifest-result').className = 'status';
  try {
    clearTimeout(saveTimer);
    await invoke('save_master_settings', { settings: masterForm() });
    showManifest(await invoke('rebuild_manifest'));
  } catch (e) {
    showManifest({ ok: false, error: String(e) });
  } finally {
    b.disabled = false;
  }
});
listen('manifest-done', (e) => showManifest(e.payload));

// --- Оптимизация аудио (mp3/wav → ogg/opus) ---

async function checkFfmpeg() {
  const out = $('ffmpeg-status');
  out.className = 'small-text muted';
  out.textContent = 'Проверка FFmpeg…';
  show(out, true);
  try {
    const ver = await invoke('check_ffmpeg', { ffmpegPath: $('m-ffmpeg').value.trim() });
    out.className = 'small-text ok';
    out.textContent = ver;
  } catch (e) {
    out.className = 'small-text warn';
    out.textContent = String(e);
  }
}
$('btn-ffmpeg-check').addEventListener('click', checkFfmpeg);

async function loadMediaStats() {
  const dp = $('m-data').value.trim();
  const elStats = $('media-stats');
  if (!dp) { elStats.textContent = 'укажите папку данных'; return; }
  try {
    const st = await invoke('media_stats', { dataPath: dp });
    if (!st.source_files) {
      elStats.textContent = 'mp3/wav/png/jpg не найдено';
    } else {
      const saved = Math.max(0, st.optimized_orig_bytes - st.optimized_bytes);
      elStats.textContent =
        `аудио: ${num(st.audio_compressible_files)} (${size(st.audio_compressible_bytes)}), картинки: ${num(st.image_compressible_files)} (${size(st.image_compressible_bytes)}) · сжато: ${num(st.optimized_files)}`
        + (saved > 0 ? ` · экономия ${size(saved)}` : '');
    }
  } catch {
    elStats.textContent = '—';
  }
}

function setMediaBusy(busy) {
  S.mediaBusy = busy;
  $('btn-media-compress').disabled = busy;
  $('btn-media-clear').disabled = busy;
  $('m-ffmpeg').disabled = busy;
  $('m-bitrate').disabled = busy;
  $('m-webp-q').disabled = busy;
  $('m-comp-audio').disabled = busy;
  $('m-comp-images').disabled = busy;
  show($('btn-media-cancel'), busy);
}

function renderMediaProgress(p) {
  show($('media-progress-box'), true);
  const pct = p.total_files ? Math.min(100, (p.done_files / p.total_files) * 100) : 0;
  $('media-bar').style.width = pct.toFixed(1) + '%';
  $('media-files').textContent = `Файлы: ${num(p.done_files)} из ${num(p.total_files)}`
    + (p.skipped_files ? ` (пропущено: ${num(p.skipped_files)})` : '');
  const saved = Math.max(0, (p.orig_bytes || 0) - (p.opt_bytes || 0));
  $('media-saved').textContent = p.orig_bytes
    ? `${size(p.orig_bytes)} → ${size(p.opt_bytes)} (экономия ${size(saved)})`
    : '';
  $('media-errors').textContent = p.errors ? `Ошибок: ${num(p.errors)}` : '';
  $('media-current').textContent = p.current || '';
}

$('btn-media-compress').addEventListener('click', async () => {
  show($('media-result'), false);
  clearTimeout(saveTimer);
  try {
    setMediaBusy(true);
    renderMediaProgress({ total_files: 0, done_files: 0, orig_bytes: 0, opt_bytes: 0, current: 'Поиск аудиофайлов…' });
    await invoke('start_media_compress', { settings: masterForm() });
  } catch (e) {
    setMediaBusy(false);
    show($('media-progress-box'), false);
    const r = $('media-result');
    r.className = 'error';
    r.textContent = String(e);
    show(r, true);
  }
});

$('btn-media-cancel').addEventListener('click', () => {
  invoke('cancel_media_compress');
});

$('btn-media-clear').addEventListener('click', async () => {
  if (!(await ask('Переместить папку со сжатыми копиями (fc-media-opt) в Корзину? Оригиналы останутся на месте.', 'Удалить'))) return;
  try {
    clearTimeout(saveTimer);
    await invoke('save_master_settings', { settings: masterForm() });
    const removed = await call('clear_media_optimized');
    toast(removed ? 'Сжатые копии перемещены в Корзину' : 'Сжатых копий не было');
    loadMediaStats();
  } catch { /* показано */ }
});

listen('media-progress', (e) => renderMediaProgress(e.payload));
listen('media-done', (e) => {
  setMediaBusy(false);
  const d = e.payload;
  const r = $('media-result');
  if (d.ok && d.progress) {
    const p = d.progress;
    renderMediaProgress(p);
    $('media-current').textContent = '';
    const saved = Math.max(0, p.orig_bytes - p.opt_bytes);
    r.className = p.cancelled || p.errors ? 'warn' : 'ok';
    r.textContent = p.cancelled
      ? `Отменено. Успело сжаться: ${num(p.compressed_files)}, экономия ${size(saved)}.`
      : p.total_files === 0
        ? 'Подходящих mp3/wav (от 200 КБ) не найдено.'
        : `Готово: сжато ${num(p.compressed_files)}, уже были актуальны ${num(p.skipped_files)}, экономия ${size(saved)}`
          + (p.errors ? `. Ошибок: ${num(p.errors)}` : '');
  } else {
    show($('media-progress-box'), false);
    r.className = 'error';
    r.textContent = d.error || 'Ошибка сжатия аудио';
  }
  show(r, true);
  loadMediaStats();
});

// --- Автообновление приложения ---

async function checkAppUpdate(loud) {
  const btnCheck = $('btn-upd-check');
  const btnInst = $('btn-upd-install');
  if (loud) {
    btnCheck.disabled = true;
    btnCheck.textContent = 'Проверка…';
  }
  try {
    const info = await invoke('check_update');
    S.appUpdate = info;
    if (info.has_update && info.download_url) {
      btnInst.textContent = `Обновить до v${info.latest_version}`;
      btnInst.title = info.notes || `Скачать и установить версию ${info.latest_version}`;
      show(btnInst, true);
      if (loud) toast(`Доступна новая версия v${info.latest_version}`);
    } else {
      show(btnInst, false);
      if (loud) toast(info.message || `У вас актуальная версия v${info.current_version}`);
    }
  } catch (e) {
    if (loud) toast(String(e), true);
  } finally {
    if (loud) {
      btnCheck.disabled = false;
      btnCheck.textContent = 'Обновления';
    }
  }
}

$('btn-upd-check').addEventListener('click', () => checkAppUpdate(true));
$('btn-upd-install').addEventListener('click', async () => {
  const u = S.appUpdate;
  if (!u || !u.download_url) return;
  let msg = `Скачать и установить Foundry Client v${u.latest_version}` + (u.size ? ` (${size(u.size)})` : '') + '? Приложение перезапустится автоматически.';
  if (u.notes) msg += '\n\n' + u.notes.slice(0, 400);
  if (!(await ask(msg, 'Обновить'))) return;
  const btn = $('btn-upd-install');
  btn.disabled = true;
  btn.textContent = 'Загрузка…';
  try {
    await invoke('install_update', { downloadUrl: u.download_url, sha256Url: u.sha256_url || null });
  } catch (e) {
    toast(String(e), true);
    btn.disabled = false;
    btn.textContent = `Обновить до v${u.latest_version}`;
  }
});

listen('update-progress', (e) => {
  const { done, total } = e.payload;
  const btn = $('btn-upd-install');
  btn.textContent = total ? `Загрузка ${Math.min(100, Math.round((done / total) * 100))}%…` : `Загрузка ${mb(done)} МБ…`;
});

// --- Встроенный туннель (Tuna / Cloudflare) ---

function renderTunnel() {
  const t = S.tunnel;
  show($('btn-tunnel-start'), !t.running);
  show($('btn-tunnel-stop'), t.running);
  $('m-tunnel-kind').disabled = t.running;
  $('m-tunnel-path').disabled = t.running;
  const st = $('tunnel-status');
  st.textContent = t.running ? (t.public_url ? `Активен (PID ${t.pid})` : 'Запускается…') : 'Остановлен';
  st.classList.toggle('ok', t.running && !!t.public_url);
}

async function pollTunnel() {
  try {
    S.tunnel = await invoke('tunnel_status');
    renderTunnel();
  } catch { /* ignore */ }
}

$('btn-tunnel-start').addEventListener('click', async () => {
  const b = $('btn-tunnel-start');
  b.disabled = true;
  try {
    clearTimeout(saveTimer);
    await invoke('start_tunnel', { settings: masterForm() });
    toast('Туннель запускается, ждём ссылку…');
    await pollTunnel();
  } catch (e) {
    toast(String(e), true);
  } finally {
    b.disabled = false;
  }
});

$('btn-tunnel-stop').addEventListener('click', async () => {
  try { await call('stop_tunnel'); } catch { /* показано */ }
  await pollTunnel();
});

listen('tunnel-url', (e) => {
  const url = String(e.payload || '');
  if (!url) return;
  $('m-public-url').value = url;
  if (S.config?.master) S.config.master.public_invite_url = url;
  checkPublicUrl();
  toast('Ссылка туннеля готова: ' + url);
  pollTunnel();
});

// --- Адреса для игроков ---

let publicCheckSeq = 0;
let publicInviteReady = '';
async function checkPublicUrl() {
  const seq = ++publicCheckSeq;
  const raw = $('m-public-url').value.trim();
  const out = $('m-public-check');
  const btn = $('btn-public-copy');
  if (!raw) {
    publicInviteReady = '';
    btn.disabled = true;
    show(out, false);
    return;
  }
  try {
    const inv = await invoke('check_invite', { url: raw });
    if (seq !== publicCheckSeq) return;
    publicInviteReady = inv.origin + inv.path;
    btn.disabled = false;
    out.className = 'small-text ok';
    out.textContent = `Готовая ссылка: ${publicInviteReady}` + (inv.radmin ? ' · Radmin VPN' : '');
    show(out, true);
  } catch (e) {
    if (seq !== publicCheckSeq) return;
    publicInviteReady = '';
    btn.disabled = true;
    out.className = 'small-text error';
    out.textContent = String(e);
    show(out, true);
  }
}
$('btn-public-copy').addEventListener('click', () => {
  if (publicInviteReady) copyText(publicInviteReady);
});

let addresses = [];
async function loadAddresses() {
  try { addresses = await invoke('local_addresses'); } catch (e) { addresses = []; toast(String(e), true); }
  renderAddresses();
}
function renderAddresses() {
  const list = $('addr-list');
  list.replaceChildren();
  const port = masterForm().port;
  if (!addresses.length) list.append(el('li', { class: 'muted' }, 'Сетевых адресов не найдено'));
  for (const a of addresses) {
    const url = `http://${a.ip}:${port}/join`;
    list.append(
      el('li', {},
        el('span', { class: 'mono' }, url),
        a.radmin ? el('span', { class: 'tag' }, 'Radmin') : el('span', { class: 'iface' }, a.iface),
        el('button', { class: 'btn small', onclick: () => copyText(url) }, 'Копировать'))
    );
  }
}
$('btn-addr-refresh').addEventListener('click', loadAddresses);

// =====================================================================
// Модули
// =====================================================================

const LOCK_HINT = 'Недоступно, пока сервер Foundry запущен';

function renderModuleLock() {
  const active = foundryActive();
  show($('mod-lock'), active);
  ['btn-mod-install', 'btn-mod-import'].forEach((id) => {
    $(id).disabled = active || S.modulesBusy;
    $(id).title = active ? LOCK_HINT : '';
  });
}

function modMessage(text, cls) {
  const m = $('mod-message');
  m.textContent = text;
  m.className = cls;
  show(m, !!text);
}

function setModulesBusy(busy) {
  S.modulesBusy = busy;
  ['btn-mod-updates', 'btn-mod-refresh'].forEach((id) => ($(id).disabled = busy));
  renderModuleLock();
  renderModules();
}

async function loadModules() {
  try {
    S.modules = await invoke('list_modules');
    S.modulesLoaded = true;
    $('mod-empty').textContent = 'Модулей нет.';
  } catch (e) {
    S.modules = [];
    $('mod-empty').textContent = String(e);
  }
  renderModules();
}

function compat(m) {
  const parts = [];
  if (m.compat_minimum) parts.push('от ' + m.compat_minimum);
  if (m.compat_verified) parts.push('проверен ' + m.compat_verified);
  return parts.join(', ') || '—';
}

function renderModules() {
  const body = $('mod-table');
  body.replaceChildren();
  const locked = foundryActive() || S.modulesBusy;
  const title = foundryActive() ? LOCK_HINT : '';
  $('mod-count').textContent = S.modules.length ? `(${S.modules.length})` : '';
  show($('mod-empty'), S.modules.length === 0);
  for (const m of S.modules) {
    const upd = S.updates[m.id];
    body.append(
      el('tr', { class: m.enabled ? '' : 'off' },
        el('td', {}, m.title || m.id),
        el('td', { class: 'id' }, m.id),
        el('td', {}, m.version || '—', upd ? el('span', { class: 'upd' }, 'доступна ' + upd.available) : null),
        el('td', {}, compat(m)),
        el('td', {}, m.enabled ? 'да' : 'нет'),
        el('td', { class: 'btns' },
          upd ? el('button', { class: 'btn small primary', disabled: locked, title, onclick: () => updateModule(m) }, 'Обновить') : null,
          el('button', { class: 'btn small', disabled: locked, title, onclick: () => toggleModule(m) }, m.enabled ? 'Отключить' : 'Включить'),
          el('button', { class: 'btn small danger', disabled: locked, title, onclick: () => removeModule(m) }, 'Удалить')))
    );
  }
}

function modProgress(on, text, pct) {
  show($('mod-progress-box'), on);
  const bar = $('mod-bar');
  bar.parentElement.classList.toggle('indeterminate', pct == null);
  bar.style.width = pct == null ? '' : pct.toFixed(1) + '%';
  $('mod-progress-text').textContent = text || '';
}

listen('module-progress', (e) => {
  const { done, total } = e.payload;
  modProgress(true, total ? `${mb(done)} из ${mb(total)} МБ` : `${mb(done)} МБ`, total ? (done / total) * 100 : null);
});
listen('module-import-progress', (e) => modProgress(true, e.payload, null));

$('btn-mod-install').addEventListener('click', async () => {
  const url = $('mod-url').value.trim();
  if (!url) { modMessage('Вставьте ссылку на module.json', 'error'); return; }
  modMessage('', '');
  setModulesBusy(true);
  modProgress(true, 'Скачивание…', null);
  try {
    const m = await invoke('install_module', { manifestUrl: url });
    modMessage(`Установлен «${m.title}» ${m.version}`, 'ok');
    $('mod-url').value = '';
    delete S.updates[m.id];
  } catch (e) {
    modMessage(String(e), 'error');
  }
  modProgress(false);
  setModulesBusy(false);
  loadModules();
});

$('btn-mod-refresh').addEventListener('click', loadModules);

$('btn-mod-updates').addEventListener('click', async () => {
  setModulesBusy(true);
  modProgress(true, 'Проверка обновлений…', null);
  try {
    const list = await invoke('check_module_updates');
    S.updates = Object.fromEntries(list.map((u) => [u.id, u]));
    modMessage(list.length ? `Доступно обновлений: ${list.length}` : 'Все модули с manifest-ссылкой обновлены', 'ok');
  } catch (e) {
    modMessage(String(e), 'error');
  }
  modProgress(false);
  setModulesBusy(false);
});

async function updateModule(m) {
  setModulesBusy(true);
  modProgress(true, `Обновление «${m.title}»…`, null);
  try {
    const r = await invoke('update_module', { id: m.id });
    delete S.updates[m.id];
    modMessage(`«${r.title}» обновлён до ${r.version}`, 'ok');
  } catch (e) {
    modMessage(String(e), 'error');
  }
  modProgress(false);
  setModulesBusy(false);
  loadModules();
}

async function toggleModule(m) {
  try {
    await call('set_module_enabled', { id: m.id, enabled: !m.enabled });
  } catch { /* показано */ }
  loadModules();
}

async function removeModule(m) {
  if (!(await ask(`Удалить модуль «${m.title}» (${m.id})? Папка модуля уйдёт в Корзину.`, 'Удалить'))) return;
  try {
    await call('remove_module', { id: m.id });
    delete S.updates[m.id];
    toast('Модуль перемещён в Корзину');
  } catch { /* показано */ }
  loadModules();
}

$('btn-mod-export').addEventListener('click', async () => {
  const path = await dialog.save({ title: 'Экспорт набора модулей', defaultPath: 'набор-модулей.json', filters: [{ name: 'Набор модулей', extensions: ['json'] }] });
  if (!path) return;
  try {
    const n = await call('export_module_set', { path });
    modMessage(`Набор сохранён: ${n} модулей → ${path}`, 'ok');
  } catch { /* показано */ }
});

$('btn-mod-import').addEventListener('click', async () => {
  const path = await dialog.open({ title: 'Импорт набора модулей', multiple: false, directory: false, filters: [{ name: 'Набор модулей', extensions: ['json'] }] });
  if (!path) return;
  setModulesBusy(true);
  modProgress(true, 'Импорт набора…', null);
  try {
    const r = await invoke('import_module_set', { path: typeof path === 'string' ? path : path.path });
    let text = `Установлено: ${r.installed.length}, пропущено: ${r.skipped.length}`;
    if (r.failed.length) text += `\nНе удалось: ` + r.failed.map(([id, err]) => `${id} — ${err}`).join('\n');
    modMessage(text, r.failed.length ? 'warn' : 'ok');
  } catch (e) {
    modMessage(String(e), 'error');
  }
  modProgress(false);
  setModulesBusy(false);
  loadModules();
});

// =====================================================================
// Запуск
// =====================================================================

async function loadConfig() {
  S.config = await invoke('get_config');
  renderServers();
}

async function init() {
  try {
    await loadConfig();
  } catch (e) {
    toast('Не удалось загрузить настройки: ' + e, true);
    S.config = { servers: [], selected_server: null, master: {}, prefetch_limit_mbps: 0 };
  }
  $('pf-limit').value = S.config.prefetch_limit_mbps || 0;
  fillMaster(S.config.master);
  if (!S.config.master.install_dir || !S.config.master.data_path) detectMasterPaths(false);
  try { logLines = await invoke('get_foundry_log'); renderLog(); } catch { /* ignore */ }
  refreshCache();
  pollPlayer();
  pollFoundry();
  pollTunnel();
  loadWorlds(false);
  loadAddresses();
  loadMediaStats();
  if (S.config.master.node_path || S.config.master.install_dir) checkNode();
  invoke('app_version').then((v) => { $('app-ver').textContent = 'v' + v; }).catch(() => {});
  setTimeout(() => checkAppUpdate(false), 2500);

  setInterval(pollPlayer, 2000);
  setInterval(pollFoundry, 2000);
  setInterval(pollTunnel, 3000);
  setInterval(() => { if (selected() && isConnected(selected().id)) refreshCache(); }, 10000);
}

init();
