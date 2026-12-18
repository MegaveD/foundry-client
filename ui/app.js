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
  modules: [],
  updates: {},
  modulesBusy: false,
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
    if (b.dataset.tab === 'master') loadAddresses();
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
  try {
    if (S.editingId) await call('update_server', { id: S.editingId, name, inviteUrl: invite_url });
    else await call('add_server', { name, inviteUrl: invite_url });
    show($('modal'), false);
    await loadConfig();
    refreshCache();
  } catch { /* ошибка уже показана */ }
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
  };
}

function fillMaster(m) {
  $('m-install').value = m.install_dir || '';
  $('m-data').value = m.data_path || '';
  $('m-node').value = m.node_path || '';
  $('m-port').value = m.port || 30000;
  $('m-share').checked = m.share_manifest !== false;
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

['m-install', 'm-data', 'm-node', 'm-port'].forEach((id) => $(id).addEventListener('input', saveMasterSoon));
['m-world', 'm-share'].forEach((id) => $(id).addEventListener('change', saveMasterSoon));
$('m-data').addEventListener('change', () => loadWorlds(true));
$('m-node').addEventListener('change', checkNode);

document.querySelectorAll('[data-browse]').forEach((b) =>
  b.addEventListener('click', async () => {
    const target = $(b.dataset.browse);
    const isNode = b.dataset.browse === 'm-node';
    const picked = await dialog.open(
      isNode
        ? { title: 'Выберите node.exe', multiple: false, directory: false, filters: [{ name: 'node.exe', extensions: ['exe'] }] }
        : { title: b.dataset.browse === 'm-install' ? 'Папка установки Foundry' : 'Папка данных Foundry', multiple: false, directory: true, defaultPath: target.value || undefined }
    );
    if (!picked) return;
    target.value = typeof picked === 'string' ? picked : picked.path || String(picked);
    saveMasterSoon();
    if (b.dataset.browse === 'm-data') loadWorlds(true);
    if (isNode) checkNode();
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

// --- Адреса для игроков ---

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
  show($('mod-lock'), foundryActive());
}

function modMessage(text, cls) {
  const m = $('mod-message');
  m.textContent = text;
  m.className = cls;
  show(m, !!text);
}

function setModulesBusy(busy) {
  S.modulesBusy = busy;
  ['btn-mod-install', 'btn-mod-updates', 'btn-mod-import', 'btn-mod-refresh'].forEach((id) => ($(id).disabled = busy));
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
  try { logLines = await invoke('get_foundry_log'); renderLog(); } catch { /* ignore */ }
  refreshCache();
  pollPlayer();
  pollFoundry();
  loadWorlds(false);
  loadAddresses();
  if (S.config.master.node_path || S.config.master.install_dir) checkNode();

  setInterval(pollPlayer, 2000);
  setInterval(pollFoundry, 2000);
  setInterval(() => { if (selected() && isConnected(selected().id)) refreshCache(); }, 10000);
}

init();
