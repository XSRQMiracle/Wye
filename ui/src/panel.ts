import { Channel, invoke } from '@tauri-apps/api/core';
import { getCurrentWindow, LogicalSize } from '@tauri-apps/api/window';
import type { Device, Notice, Snapshot, Status } from './state';
import { button, checkbox, element, label, setLanguage, t } from './view';
import { debug } from './debug';
import './style.css';

const panel = document.querySelector<HTMLElement>('#panel')!;
const win = getCurrentWindow();
const openRows = new Set<string>();
let snapshot: Snapshot | undefined;
let menuOpen = false;
let aboutOpen = false;
let absentOpen = false;
let editing = false;
let resumeAt = 0;
let releaseTimer = 0;
let error = '';
let copied = false;
let info = {version: '', platform: '', system_language: navigator.language};
let panelHeight = 0;

function report(reason: unknown) {
  error = String(reason);
  render();
}
function call(name: string, args?: Record<string, unknown>) {
  void invoke(name, args).catch(report);
}
function command(kind: string, fields: Record<string, unknown> = {}) {
  call('engine_cmd', {cmd: {kind, ...fields}});
}
function viewChange(fn: () => void) {
  fn();
  render();
}
function status(s: Status) {
  if (s.kind === 'running') return t('status.running', {mode: t('mode.' + s.mode)});
  if (s.kind === 'failed') {
    if (['os_too_old', 'rdp'].includes(s.reason)) return t('status.failed.' + s.reason);
    return t('status.failed.unknown', {reason: s.reason});
  }
  return t('status.' + s.kind);
}

function deviceState(d: Device) {
  if (d.late_by_ms > 2) return t('state.late', {ms: Math.round(d.late_by_ms)});
  if (d.state.kind === 'playing' && d.debug && Math.abs(d.debug.error_ms) >= 2) return t('dot.adjusting');
  return t('state.' + d.state.kind, {message: d.state.message});
}
function indicator(d: Device) {
  if (d.state.kind === 'error' || d.state.kind === 'busy') return 'red';
  if (d.state.kind === 'absent' || !d.enabled) return 'gray';
  if (['starting', 'hands_free'].includes(d.state.kind) || d.late_by_ms > 2 || (d.debug && Math.abs(d.debug.error_ms) >= 2)) return 'amber';
  return 'green';
}
function select(key: string, value: string, choices: string[], prefix: string, change: (v: string) => void) {
  const row = element('label', 'select-row');
  const select = element('select');
  select.dataset.focus = key;
  for (const choice of choices) {
    const opt = element('option', '', t(prefix + choice));
    opt.value = choice;
    select.append(opt);
  }
  select.value = value;
  select.onchange = () => change(select.value);
  row.append(element('span', '', t(key)), select);
  return row;
}

function menu(s: Snapshot) {
  const region = element('section', 'settings');
  region.setAttribute('aria-label', t('controls.menu'));
  const p = s.settings;
  region.append(checkbox(t('menu.launch_at_login'), p.launch_at_login, on => call('set_launch_at_login', {on}), 'login'));
  const advanced = button('menu.advanced', () => command('set_show_advanced', {on: !p.show_advanced}), 'disclosure');
  advanced.setAttribute('aria-expanded', String(p.show_advanced));
  region.append(advanced);
  if (p.show_advanced) {
    const list = element('div', 'advanced');
    list.append(select('menu.policy', s.policy, ['auto', 'prefer_reference', 'prefer_takeover'], 'policy.', policy => command('set_policy', {policy})));
    for (const key of ['high_quality', 'show_virtual', 'follow_system_volume', 'show_debug'] as const) {
      list.append(checkbox(t('menu.' + key), p[key], on => command('set_' + key, {on}), key));
    }
    list.append(checkbox(t('menu.alignment_clicks'), p.alignment_clicks, on => command('alignment_clicks', {on}), 'clicks'));
    const calibrate = button('menu.calibrate_all', () => command('calibrate_all'));
    calibrate.disabled = s.calibrating;
    list.append(calibrate);
    region.append(list);
  }
  region.append(select('menu.language', p.language, ['system', 'zh-Hans', 'en'], 'language.', tag => command('set_language', {tag})));
  const footer = element('div', 'actions');
  footer.append(button('menu.about', () => viewChange(() => { aboutOpen = true; menuOpen = false; })), button('menu.quit', () => call('quit')));
  region.append(footer);
  return region;
}

function banner(n: Notice) {
  const box = element('div', 'notice');
  const key = n.kind === 'calibration_failed' ? 'notice.calibration_failed.' + n.reason : 'notice.' + n.kind;
  const message = t(key, { ...n, ms: Math.round(Number(n.ms)), latency_ms: Number(n.latency_ms).toFixed(1), app: n.app ?? t('notice.hands_free.unknown_app') });
  if (!message) return;
  box.append(element('p', '', message));
  const actions = element('div', 'actions');
  const add = (key: string, action: () => void) => actions.append(button('action.' + key, action));
  const id = n.device;
  switch (n.kind) {
    case 'permission_needed':
      add('open_settings', () => command('open_permission_settings'));
      add('relaunch', () => call('relaunch'));
      break;
    case 'restart_required': add('relaunch', () => call('relaunch')); break;
    case 'mic_permission_needed': add('open_settings', () => command('open_mic_settings')); break;
    case 'former_default_mirrored': add('uncheck', () => command('set_enabled', {id, on: false})); break;
    case 'recalibrate_suggested': add('calibrate', () => command('start_calibration', {id})); break;
    case 'mirror_late':
    case 'lip_sync':
      if (info.platform === 'windows') add('open_sound_settings', () => command('open_sound_settings'));
      else add('make_default', () => command('make_default', {id: n.suggest ?? id}));
      break;
    case 'cannot_mute_default': add('open_sound_settings', () => command('open_sound_settings')); break;
    case 'calibration_awaiting_start':
      add('begin', () => command('confirm_calibration'));
      add('cancel', () => command('cancel_calibration'));
      break;
    case 'calibration_progress': add('cancel', () => command('cancel_calibration')); break;
    case 'calibration_failed':
      if (n.reason === 'mic_denied') add('open_settings', () => command('open_mic_settings'));
      else if (['too_quiet', 'inconsistent'].includes(String(n.reason))) add('retry', () => command('start_calibration', {id}));
      break;
  }
  if (actions.childElementCount) box.append(actions);
  return box;
}

// Keep a dragged slider or partly entered number mounted while engine updates arrive.
// The trailing update sends the final position even for a drag shorter than 30 ms.
function control(d: Device, offset: boolean) {
  const row = element('div', offset ? 'range-row offset' : 'range-row');
  const slider = element('input');
  slider.type = 'range';
  slider.min = offset ? '-200' : '0';
  slider.max = offset ? '500' : '100';
  slider.step = offset ? '0.1' : '1';
  const current = offset ? d.offset_ms : Math.round((d.volume ?? 1) * 100);
  slider.value = String(current);
  const key = offset ? 'controls.offset_label' : 'controls.volume_label';
  label(slider, t(key, {name: d.name}));
  slider.dataset.focus = key + d.id;
  const number = element('input');
  const value = element('output');
  value.textContent = current + '%';
  let last = -Infinity;
  let timer = 0;
  let fine = false;
  function send(v: number) {
    last = performance.now();
    if (offset) command('set_offset', {id: d.id, ms: v});
    else command('set_volume', {id: d.id, volume: v / 100});
  }
  function update(v: number, final: boolean) {
    clearTimeout(timer);
    slider.value = String(v);
    number.value = String(v);
    value.textContent = v + '%';
    const wait = Math.max(0, 30 - (performance.now() - last));
    if (final || !wait) send(v);
    else timer = window.setTimeout(() => send(v), wait);
  }
  function release() {
    editing = false;
    resumeAt = performance.now() + 300;
    clearTimeout(releaseTimer);
    releaseTimer = window.setTimeout(render, 310);
  }
  slider.onpointerdown = ev => { editing = true; fine = ev.altKey; slider.setPointerCapture(ev.pointerId); };
  slider.onpointerup = slider.onpointercancel = release;
  slider.onkeydown = ev => { fine = ev.altKey; slider.step = offset && ev.altKey ? '0.1' : '1'; };
  slider.oninput = () => { const v = slider.valueAsNumber; update(offset && !fine ? Math.round(v) : v, false); };
  slider.onchange = () => { update(slider.valueAsNumber, true); release(); };
  slider.ondblclick = () => { update(offset ? 0 : 100, true); release(); };
  row.append(slider);
  if (offset) {
    number.type = 'number';
    number.min = slider.min; number.max = slider.max; number.step = '0.1'; number.value = String(current);
    label(number, t(key, {name: d.name}));
    number.dataset.focus = 'offset-number' + d.id;
    number.onfocus = () => { editing = true; };
    number.onchange = () => { if (Number.isFinite(number.valueAsNumber)) update(Math.max(-200, Math.min(500, number.valueAsNumber)), true); };
    number.onblur = release;
    number.onkeydown = e => { if (e.key === 'Enter') number.blur(); };
    row.append(number, element('span', 'unit', t('controls.ms')));
  } else row.append(value);
  return row;
}

function device(d: Device, name: string, calibrating: boolean) {
  const row = element('article', 'device');
  const head = element('div', 'device-head');
  const check = checkbox(name, d.enabled, on => command('set_enabled', {id: d.id, on}), 'enable' + d.id);
  label(check.querySelector('input')!, t('controls.enable_label', {name}));
  const icons: Record<string, string> = {built_in: '◖', bluetooth: '♬', bluetooth_le: '♬', usb: '⎇', hdmi: '▣', display_port: '▣', air_play: '△', virtual: '⌁'};
  const icon = element('span', 'transport', icons[d.transport] ?? '♪');
  icon.setAttribute('aria-hidden', 'true');
  icon.title = t('transport.' + d.transport);
  check.querySelector('span')!.before(icon);
  head.append(check);
  if (d.is_default) head.append(element('span', 'badge', t('badge.default')));
  if (d.high_latency) head.append(element('span', 'badge', t('badge.high_latency')));
  row.append(head);
  if (d.state.kind === 'absent') {
    const forget = button('controls.forget', () => command('forget_device', {id: d.id}));
    label(forget, t('controls.forget_label', {name}));
    row.append(forget);
    return row;
  }
  if (!d.enabled) return row;
  const detail = element('div', 'detail');
  const state = element('div', 'state');
  if (d.volume === null) state.append(element('span', '', t('controls.system_volume') + ' · '));
  state.append(element('i', 'dot ' + indicator(d)), document.createTextNode(deviceState(d)));
  detail.append(state);
  if (d.volume !== null) detail.append(control(d, false));
  const toggler = button('controls.latency', () => viewChange(() => {
    if (openRows.has(d.id)) openRows.delete(d.id); else openRows.add(d.id);
  }), 'disclosure');
  toggler.dataset.focus += d.id;
  toggler.setAttribute('aria-expanded', String(openRows.has(d.id)));
  label(toggler, t('controls.latency_toggle', {name}));
  const bar = element('div', 'latency-title');
  bar.append(toggler);
  if (d.needs_calibration) bar.append(element('span', 'hint', t('badge.needs_calibration')));
  detail.append(bar);
  if (openRows.has(d.id)) {
    detail.append(element('div', 'field-name', t('controls.offset')), control(d, true));
    const actions = element('div', 'actions');
    const calibrate = button('controls.calibrate', () => command('start_calibration', {id: d.id}));
    calibrate.disabled = calibrating;
    actions.append(calibrate);
    if (d.calibrated) {
      const text = d.calibrated_latency_ms != null
        ? t('controls.calibrated', {measured: d.calibrated_latency_ms.toFixed(1), reported: d.reported_latency_ms.toFixed(1)}) : t('controls.calibrated_short');
      detail.append(element('p', 'hint', text));
      actions.append(button('controls.clear_calibration', () => command('clear_calibration', {id: d.id})));
    }
    detail.append(actions);
  }
  row.append(detail);
  return row;
}

function copyDiagnostics() {
  const text = invoke<string>('diagnostics');
  const copy = 'ClipboardItem' in window
    ? navigator.clipboard.write([new ClipboardItem({'text/plain': text.then(s => new Blob([s], {type: 'text/plain'}))})])
    : text.then(s => navigator.clipboard.writeText(s));
  void copy.then(() => {
    copied = true; render(); setTimeout(() => {copied = false; render();}, 1800);
  }).catch(report);
}

function render() {
  if (editing || performance.now() < resumeAt) return;
  const s = snapshot;
  if (!s) {
    if (error) panel.replaceChildren(element('p', 'notice', error));
    return;
  }
  const focused = (document.activeElement as HTMLElement | null)?.dataset.focus;
  const scroll = document.documentElement.scrollTop;
  setLanguage(s.settings.language, info.system_language);
  document.title = t('app.name');
  const header = element('header');
  const title = element('div', 'title');
  title.append(element('h1', '', t('app.name')), element('p', 'status', status(s.status)));
  const paused = s.status.kind === 'paused';
  const toggleMenu = button('controls.menu', () => viewChange(() => {menuOpen = !menuOpen; aboutOpen = false;}), 'icon', '⚙︎');
  toggleMenu.setAttribute('aria-expanded', String(menuOpen));
  header.append(title, button(paused ? 'controls.resume' : 'controls.pause', () => command('set_paused', {paused: !paused}), 'icon', paused ? '▶' : 'Ⅱ'), toggleMenu);
  const content = document.createDocumentFragment();
  content.append(header);
  if (error) {
    const p = element('div', 'notice', error);
    p.setAttribute('role', 'alert');
    p.append(button('controls.close', () => viewChange(() => {error = '';})));
    content.append(p);
  }
  if (menuOpen) content.append(menu(s));
  if (aboutOpen) {
    const about = element('section', 'about');
    about.append(element('h2', '', t('about.title')), element('p', '', t('about.version', info)), element('p', '', t('about.description')), element('p', '', t('about.license')), button('about.check_updates', () => call('open_releases')), button('controls.close', () => viewChange(() => {aboutOpen = false;})));
    content.append(about);
  }
  const notices = s.notices.filter(n => n.kind !== 'clock_out_of_range' && !(n.kind === 'calibration_failed' && n.reason === 'cancelled'));
  const priority = (n: Notice) => ['calibration_awaiting_start','calibration_progress','permission_needed','mic_permission_needed','calibration_failed'].includes(n.kind) ? 0 : 1;
  for (const notice of notices.sort((a, b) => priority(a) - priority(b)).slice(0, 2)) {
    const b = banner(notice); if (b) content.append(b);
  }
  const sorted = [...s.devices].sort((a,b) => Number(b.is_default)-Number(a.is_default) || Number(b.enabled)-Number(a.enabled) || a.name.localeCompare(b.name, document.documentElement.lang));
  const name = (d: Device) => sorted.filter(other => other.name === d.name).length > 1 ? d.name + ' · ' + t('transport.' + d.transport) : d.name;
  const online = sorted.filter(d => d.state.kind !== 'absent');
  for (const d of online) content.append(device(d, name(d), s.calibrating));
  if (!online.length) content.append(element('p', 'empty', t('controls.no_devices')));
  const absent = sorted.filter(d => d.state.kind === 'absent');
  if (absent.length) {
    const toggle = button('controls.absent_devices', () => viewChange(() => {absentOpen = !absentOpen;}), 'disclosure absent');
    toggle.textContent = t('controls.absent_devices', {count: absent.length});
    toggle.setAttribute('aria-expanded', String(absentOpen));
    content.append(toggle);
    if (absentOpen) for (const d of absent) content.append(device(d, name(d), s.calibrating));
  }
  if (s.settings.show_debug) {
    const section = debug(s);
    const actions = element('div','actions');
    actions.append(button(copied ? 'debug.copied' : 'debug.copy', copyDiagnostics), button('debug.open_logs', () => call('open_log_directory')));
    section.append(actions); content.append(section);
  }
  panel.replaceChildren(content);
  if (focused) panel.querySelector<HTMLElement>('[data-focus="' + CSS.escape(focused) + '"]')?.focus({preventScroll: true});
  document.documentElement.scrollTop = scroll;
  const height = Math.min(560, Math.max(80, Math.ceil(panel.getBoundingClientRect().height)));
  if (height !== panelHeight) {
    panelHeight = height;
    void win.setSize(new LogicalSize(340, height)).catch(report);
  }
}

document.onkeydown = ev => {
  if (ev.key === 'Escape' && (aboutOpen || menuOpen)) viewChange(() => {aboutOpen = false; menuOpen = false;});
};

async function init() {
  info = await invoke('app_info');
  const channel = new Channel<Snapshot>();
  channel.onmessage = next => { snapshot = next; render(); };
  await invoke('subscribe', {channel});
}
void init().catch(report);
