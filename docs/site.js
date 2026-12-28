const menu = document.querySelector('#menu');
const nav = document.querySelector('#main-nav');
const compact = window.matchMedia('(max-width: 780px)');

function setMenu(open) {
  nav.classList.toggle('open', open);
  menu.setAttribute('aria-expanded', String(open));
  menu.setAttribute('aria-label', open ? '收起导航' : '展开导航');
}

menu.addEventListener('click', () => {
  const open = !nav.classList.contains('open');
  setMenu(open);
  if (open) nav.querySelector('a').focus({ preventScroll: true });
});
document.addEventListener('click', event => {
  if (nav.classList.contains('open') && !menu.contains(event.target)) setMenu(false);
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

const viewer = document.querySelector('.viewer');
const scrollArea = viewer.querySelector('.image-scroll');
const zoom = viewer.querySelector('.zoom');
const large = zoom.querySelector('img');

// Zoom around the selected part of the interface, or the centre for keyboard users.
function setZoom(enlarged, event) {
  let u = 0.5;
  let v = 0.5;
  if (enlarged && event.detail) {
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

for (const shot of document.querySelectorAll('[data-zoom]')) {
  shot.addEventListener('click', event => {
    if (!viewer.showModal || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) return;
    event.preventDefault();
    const image = shot.querySelector('img');
    large.src = shot.href;
    large.alt = image.alt;
    large.width = image.getAttribute('width');
    large.height = image.getAttribute('height');
    viewer.showModal();
    if (compact.matches) setZoom(true, event);
  });
}
viewer.querySelector('.close').addEventListener('click', () => viewer.close());
viewer.addEventListener('click', event => {
  if (event.target === viewer) viewer.close();
});
viewer.addEventListener('close', () => setZoom(false));

zoom.addEventListener('click', event => {
  setZoom(zoom.getAttribute('aria-pressed') === 'false', event);
});
