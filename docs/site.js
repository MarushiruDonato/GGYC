/* GG远程介绍页交互脚本（零外部依赖） */

// ------------------------------------------------------------
// 1. Mobile navigation drawer
// ------------------------------------------------------------
const menu = document.querySelector('#menu');
const nav = document.querySelector('#main-nav');
const compact = window.matchMedia('(max-width: 780px)');

function setMenu(open) {
  if (!menu || !nav) return;
  nav.classList.toggle('open', open);
  menu.setAttribute('aria-expanded', String(open));
  menu.setAttribute('aria-label', open ? '收起导航' : '展开导航');
}

if (menu && nav) {
  menu.addEventListener('click', () => {
    const open = !nav.classList.contains('open');
    setMenu(open);
    if (open) nav.querySelector('a')?.focus({ preventScroll: true });
  });
  document.addEventListener('click', event => {
    if (nav.classList.contains('open') && !menu.contains(event.target) && !nav.contains(event.target)) {
      setMenu(false);
    }
  });
  document.addEventListener('focusin', event => {
    if (nav.classList.contains('open') && !nav.contains(event.target) && event.target !== menu) {
      setMenu(false);
    }
  });
  document.addEventListener('keydown', event => {
    if (event.key === 'Escape' && nav.classList.contains('open')) {
      setMenu(false);
      menu.focus();
    }
  });
  compact.addEventListener('change', () => setMenu(false));
  for (const link of nav.querySelectorAll('a')) {
    link.addEventListener('click', () => {
      if (compact.matches) setMenu(false);
    });
  }
}

// ------------------------------------------------------------
// 2. Shared accessible tab controller (selection follows focus)
// ------------------------------------------------------------
function initTabs(tablist, onSelect) {
  const tabs = [...tablist.querySelectorAll('[role="tab"]')];
  if (!tabs.length) return () => {};

  const panelMap = new Map();
  for (const tab of tabs) {
    const panel = document.querySelector(`[role="tabpanel"][aria-labelledby="${tab.id}"]`);
    if (panel) panelMap.set(tab, panel);
  }

  function selectTab(target, focusTab = false) {
    for (const tab of tabs) {
      const active = tab === target;
      tab.setAttribute('aria-selected', String(active));
      tab.setAttribute('tabindex', active ? '0' : '-1');
      const panel = panelMap.get(tab);
      if (panel) {
        if (active) {
          panel.hidden = false;
          panel.setAttribute('tabindex', '0');
        } else {
          panel.hidden = 'until-found';
          panel.removeAttribute('tabindex');
        }
      }
    }
    if (focusTab) {
      target.focus();
      target.scrollIntoView?.({ block: 'nearest', inline: 'nearest' });
    }
    onSelect?.(target);
  }

  for (const tab of tabs) {
    tab.addEventListener('click', () => selectTab(tab));
    tab.addEventListener('keydown', event => {
      const idx = tabs.indexOf(tab);
      let nextIdx = idx;
      if (event.key === 'ArrowRight') nextIdx = (idx + 1) % tabs.length;
      else if (event.key === 'ArrowLeft') nextIdx = (idx - 1 + tabs.length) % tabs.length;
      else if (event.key === 'Home') nextIdx = 0;
      else if (event.key === 'End') nextIdx = tabs.length - 1;
      else return;
      event.preventDefault();
      selectTab(tabs[nextIdx], true);
    });

    const panel = panelMap.get(tab);
    panel?.addEventListener('beforematch', () => selectTab(tab));
  }

  return selectTab;
}

// Quick start tabs
const guideTablist = document.querySelector('[data-tabs="guide"]');
if (guideTablist) {
  initTabs(guideTablist);
}

// ------------------------------------------------------------
// 3. Scene 1 interactive mock device switcher
// ------------------------------------------------------------
const mockDevices = {
  home: {
    pill: '已选：家里电脑 · 18 ms',
    route: '公网 NAT 直连',
    rtt: '18.4 ms',
    preset: '跟随 · 60 fps · 低延迟',
  },
  office: {
    pill: '已选：公司工作站 · 24 ms',
    route: '公网 NAT 直连',
    rtt: '24.1 ms',
    preset: '1080p · 60 fps · 均衡',
  },
};

const deviceButtons = [...document.querySelectorAll('#scene-mock-app .mock-device')];
const activePillText = document.querySelector('#mock-active-text');
const mockRoute = document.querySelector('#mock-route');
const mockRtt = document.querySelector('#mock-rtt');
const mockPreset = document.querySelector('#mock-preset');

for (const btn of deviceButtons) {
  btn.addEventListener('click', () => {
    const info = mockDevices[btn.dataset.device];
    if (!info) return;
    for (const other of deviceButtons) {
      const selected = other === btn;
      other.classList.toggle('is-selected', selected);
      other.setAttribute('aria-pressed', String(selected));
    }
    if (activePillText) activePillText.textContent = info.pill;
    if (mockRoute) mockRoute.textContent = info.route;
    if (mockRtt) mockRtt.textContent = info.rtt;
    if (mockPreset) mockPreset.textContent = info.preset;
  });
}

// ------------------------------------------------------------
// 4. Quick Start pairing code generator & copy
// ------------------------------------------------------------
const pairCodeEl = document.querySelector('#demo-pair-code');
const regenBtn = document.querySelector('#regen-code');
const copyBtn = document.querySelector('#copy-code');
const copyLabel = document.querySelector('#copy-code-label');
const CODE_ALPHABET = 'ABCDEFGHJKLMNPQRSTUVWXYZ23456789';
let copyResetTimer = 0;

function generatePairCode() {
  const bytes = new Uint8Array(8);
  crypto.getRandomValues(bytes);
  let out = '';
  for (let i = 0; i < 8; i++) {
    out += CODE_ALPHABET[bytes[i] % CODE_ALPHABET.length];
    if (i === 3) out += '-';
  }
  return out;
}

if (regenBtn && pairCodeEl) {
  regenBtn.addEventListener('click', () => {
    pairCodeEl.textContent = generatePairCode();
    if (copyLabel) copyLabel.textContent = '复制配对码';
  });
}

if (copyBtn && pairCodeEl && copyLabel) {
  copyBtn.addEventListener('click', async () => {
    const code = pairCodeEl.textContent.trim();
    let ok = false;
    try {
      await navigator.clipboard.writeText(code);
      ok = true;
    } catch {
      const input = document.createElement('input');
      input.value = code;
      document.body.appendChild(input);
      input.select();
      try { ok = document.execCommand('copy'); } catch { ok = false; }
      input.remove();
    }
    copyLabel.textContent = ok ? '已复制' : '请手动复制';
    clearTimeout(copyResetTimer);
    copyResetTimer = setTimeout(() => {
      copyLabel.textContent = '复制配对码';
    }, 1800);
  });
}

// ------------------------------------------------------------
// 5. Screenshot Lightbox Dialog (closedby + top-layer exit fallback)
// ------------------------------------------------------------
const viewer = document.querySelector('.viewer');
const scrollArea = viewer?.querySelector('.image-scroll');
const zoom = viewer?.querySelector('.zoom');
const large = zoom?.querySelector('img');
const caption = document.querySelector('#viewer-caption');

let supportsDisplayTransition;
function canTransitionDisplay() {
  if (supportsDisplayTransition !== undefined) return supportsDisplayTransition;
  if (!window.CSS?.supports?.('transition-behavior', 'allow-discrete') || !document.body) {
    return false;
  }
  const probe = document.createElement('div');
  probe.style.cssText = 'transition: display 1s allow-discrete !important; display: block;';
  document.body.appendChild(probe);
  getComputedStyle(probe).display;
  probe.style.display = 'none';
  supportsDisplayTransition = getComputedStyle(probe).display === 'block';
  probe.remove();
  return supportsDisplayTransition;
}

function supportsTopLayerExit() {
  return Boolean(window.CSS?.supports?.('overlay', 'auto') && canTransitionDisplay());
}

async function closeTopLayer(element) {
  if (!element?.open) return;
  if (!supportsTopLayerExit()) {
    element.setAttribute('data-closing', '');
    const animations = element.getAnimations?.({ subtree: true }) ?? [];
    if (animations.length > 0) {
      await Promise.race([
        Promise.allSettled(animations.map(a => a.finished)),
        new Promise(r => setTimeout(r, 800)),
      ]);
    }
    if (!element.hasAttribute('data-closing')) return;
    element.removeAttribute('data-closing');
  }
  element.close();
}

function setZoom(enlarged, event) {
  if (!zoom || !scrollArea) return;
  let u = 0.5;
  let v = 0.5;
  if (enlarged && event?.detail) {
    const { x, y, width, height } = event.currentTarget.getBoundingClientRect();
    u = (event.clientX - x) / width;
    v = (event.clientY - y) / height;
  }
  zoom.setAttribute('aria-pressed', String(enlarged));
  zoom.setAttribute('aria-label', enlarged ? '缩小截图' : '放大截图');
  if (enlarged) {
    scrollArea.scrollTo(
      u * zoom.offsetWidth - scrollArea.clientWidth / 2,
      v * zoom.offsetHeight - scrollArea.clientHeight / 2
    );
  }
}

if (viewer && scrollArea && zoom && large) {
  for (const shot of document.querySelectorAll('[data-zoom]')) {
    shot.addEventListener('click', event => {
      if (!viewer.showModal || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) return;
      event.preventDefault();
      const image = shot.querySelector('img');
      large.src = shot.href;
      large.alt = image?.alt ?? '';
      if (image) {
        large.width = image.getAttribute('width');
        large.height = image.getAttribute('height');
      }
      if (caption) caption.textContent = shot.dataset.caption ?? image?.alt ?? '';
      viewer.removeAttribute('data-closing');
      viewer.showModal();
      if (compact.matches) setZoom(true, event);
    });
  }

  viewer.querySelector('.close')?.addEventListener('click', () => closeTopLayer(viewer));

  viewer.addEventListener('cancel', event => {
    event.preventDefault();
    closeTopLayer(viewer);
  });

  // Fallback for browsers without <dialog closedby="any">
  if (!('closedBy' in HTMLDialogElement.prototype)) {
    viewer.addEventListener('click', event => {
      if (event.target !== viewer) return;
      const rect = viewer.getBoundingClientRect();
      const isContent =
        rect.top <= event.clientY &&
        event.clientY <= rect.top + rect.height &&
        rect.left <= event.clientX &&
        event.clientX <= rect.left + rect.width;
      if (!isContent) closeTopLayer(viewer);
    });
  }

  viewer.addEventListener('close', () => setZoom(false));
  zoom.addEventListener('click', event => {
    setZoom(zoom.getAttribute('aria-pressed') === 'false', event);
  });
}
