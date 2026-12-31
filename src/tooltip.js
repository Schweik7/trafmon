const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const WIDTH = 230;

const tip  = document.getElementById('tip');
const head = document.getElementById('tip-head');
const list = document.getElementById('tip-list');

// ── Theme + opacity (shared with the main window via localStorage) ──
tip.dataset.theme = localStorage.getItem('theme') || 'dark';
tip.style.opacity = String(parseFloat(localStorage.getItem('opacity')) || 1);
listen('toggle-theme', () => {
  tip.dataset.theme = tip.dataset.theme === 'dark' ? 'light' : 'dark';
});
listen('set-opacity', (e) => { tip.style.opacity = String(e.payload); });

// ── Language (persisted; default Chinese) ──
let lang = localStorage.getItem('lang') || 'zh';
const T = {
  zh: { proc: '进程网速', admin: '需以管理员身份运行', nic: '网卡', empty: '— 暂无流量 —' },
  en: { proc: 'Per-process', admin: 'Run as Administrator', nic: 'NIC', empty: '— no traffic —' },
};
const tr = () => T[lang] || T.zh;
listen('set-lang', async (e) => {
  lang = e.payload;
  localStorage.setItem('lang', lang);
  render(latest);
  await resizeToContent();
});

function fmtShort(bps) {
  if (bps >= 1_048_576) return (bps / 1_048_576).toFixed(1) + ' M';
  if (bps >= 1024) return Math.round(bps / 1024) + ' K';
  return bps + ' B';
}

function measureContentHeight() {
  const style = getComputedStyle(tip);
  const chromeY =
    parseFloat(style.borderTopWidth) +
    parseFloat(style.borderBottomWidth) +
    parseFloat(style.paddingTop) +
    parseFloat(style.paddingBottom);
  const headRect = head.getBoundingClientRect();
  const listRect = list.getBoundingClientRect();
  return Math.max(1, Math.ceil(listRect.bottom - headRect.top + chromeY));
}

async function resizeToContent() {
  if (!latest) return;
  const height = measureContentHeight();
  // Let the backend resize AND position the popup in physical pixels using the
  // main widget's monitor DPI, avoiding wrong-monitor LogicalSize scaling when
  // moving across mixed-DPI displays.
  await invoke('place_detail', { width: WIDTH, height });
}

function renderMsg(headText, msg) {
  head.textContent = headText;
  list.innerHTML = '';
  const m = document.createElement('div');
  m.className = 'tip-msg';
  m.textContent = msg;
  list.appendChild(m);
}

function renderProcs(info) {
  head.textContent = `${tr().nic} ${info.interface}`;
  list.innerHTML = '';
  for (const p of info.procs) {
    const row = document.createElement('div');
    row.className = 'tip-row';

    const name = document.createElement('span');
    name.className = 'tip-name';
    name.textContent = p.name;
    name.title = p.name;

    const up = document.createElement('span');
    up.className = 'tip-rate up';
    up.textContent = '↑ ' + fmtShort(p.up_bps);

    const down = document.createElement('span');
    down.className = 'tip-rate down';
    down.textContent = '↓ ' + fmtShort(p.down_bps);

    row.append(name, up, down);
    list.appendChild(row);
  }
}

let latest = null;
function render(info) {
  if (!info) return;
  const s = tr();
  if (!info.available) {
    renderMsg(s.proc, s.admin);
  } else if (!info.procs.length) {
    renderMsg(`${s.nic} ${info.interface}`, s.empty);
  } else {
    renderProcs(info);
  }
}

// Per-process rates, pushed once per second by the Rust sampler (see main.js
// for why this isn't a local timer — doubly true here, since this window is
// hidden most of the time and hidden windows are throttled hardest).
listen('net-procs', async (e) => {
  latest = e.payload;
  render(latest);
  // Layout measurements are meaningless while hidden; resize when shown.
  if (!document.hidden) await resizeToContent();
});

document.addEventListener('visibilitychange', () => {
  if (!document.hidden) resizeToContent();
});
