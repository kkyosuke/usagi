'use strict';

const select = (query) => document.querySelector(query);
const menu = select('.menu');
const header = select('.site-head');
menu.hidden = false;
function toggleMenu(open) {
  menu.setAttribute('aria-expanded', String(open));
}
menu.addEventListener('click', () => {
  const opening = menu.getAttribute('aria-expanded') !== 'true';
  toggleMenu(opening);
  if (opening) select('#nav a').focus({ preventScroll: true });
});
document.addEventListener('click', (event) => {
  if (!header.contains(event.target) || event.target.closest('a')) toggleMenu(false);
});
document.addEventListener('keydown', (event) => {
  if (event.key === 'Escape' && menu.getAttribute('aria-expanded') === 'true') {
    toggleMenu(false);
    menu.focus();
  }
});
header.addEventListener('focusout', (event) => {
  if (event.relatedTarget && !header.contains(event.relatedTarget)) toggleMenu(false);
});

const steps = [...document.querySelectorAll('.step button')];
const marks = document.querySelectorAll('.marks span');
const next = select('#next');
let current = 0;
function showStep(index) {
  current = index;
  steps.forEach((step, i) => {
    const active = i === current;
    step.setAttribute('aria-pressed', String(active));
    step.parentElement.classList.toggle('active', active);
    marks[i].classList.toggle('current', active);
    document.getElementById(step.getAttribute('aria-controls')).hidden = !active;
  });
  next.textContent = current === steps.length - 1 ? '最初に戻る' : '次の操作';
}
steps.forEach((step, index) => step.addEventListener('click', () => showStep(index)));
next.addEventListener('click', () => showStep((current + 1) % steps.length));
select('.watch').addEventListener('click', () => showStep(0));
showStep(0);

const gardenImage = select('#garden-img');
const zoom = select('#zoom');
const zoomImage = zoom.querySelector('img');
const views = [...document.querySelectorAll('[data-view]')];
const motion = select('#motion');
const caption = select('#caption');
const quiet = matchMedia('(prefers-reduced-motion: reduce)');
const gallery = {
  night: { src: gardenImage.getAttribute('src'), alt: gardenImage.alt, label: caption.textContent },
  small: {
    src: './assets/session-garden-small.png',
    alt: '小さなドット絵で7羽を表示するSession Garden',
    label: '端末の広さとうさぎの数に応じて、小さなドット絵に切り替わります。'
  },
  ascii: {
    src: './assets/session-garden.gif',
    alt: '文字絵のうさぎがPRのマージをお祝いするSession Gardenの例',
    label: '文字絵のうさぎも、作業中と入力待ちで動きが変わります。'
  }
};
let animated = false;
function setMotion(play) {
  animated = play;
  gardenImage.src = play ? gallery.ascii.src : './assets/session-garden.png';
  if (zoom.open) zoomImage.src = gardenImage.src;
  motion.textContent = play ? '静止画に切り替え' : 'アニメーションを再生';
}
motion.addEventListener('click', () => setMotion(!animated));
views.forEach((button) => button.addEventListener('click', () => {
  views.forEach((item) => item.setAttribute('aria-pressed', String(item === button)));
  const name = button.dataset.view;
  const item = gallery[name];
  gardenImage.alt = item.alt;
  caption.textContent = item.label;
  motion.hidden = name !== 'ascii';
  if (motion.hidden) gardenImage.src = item.src;
  else setMotion(!quiet.matches);
}));
quiet.addEventListener('change', () => {
  if (quiet.matches && !motion.hidden) setMotion(false);
});

function expand() {
  zoomImage.src = gardenImage.src;
  zoomImage.alt = gardenImage.alt;
  zoom.showModal();
}
select('#expand-garden').addEventListener('click', expand);
select('.shot').addEventListener('click', expand);
zoom.querySelector('button').addEventListener('click', () => zoom.close());
zoom.addEventListener('click', (event) => {
  if (event.target === zoom) zoom.close();
});
zoom.addEventListener('close', () => zoomImage.removeAttribute('src'));

const status = select('#status');
let timer;
function notify(message) {
  clearTimeout(timer);
  status.textContent = message;
  timer = setTimeout(() => { status.textContent = ''; }, 2700);
}
document.querySelectorAll('.cmd').forEach((row) => {
  const code = row.querySelector('code');
  const button = document.createElement('button');
  button.type = 'button';
  button.className = 'icon-btn';
  button.setAttribute('aria-label', row.previousElementSibling.textContent + 'のコマンドをコピー');
  button.title = 'コピー';
  button.innerHTML = '<svg class="ico" aria-hidden="true"><use href="#copy"/></svg>';
  let reset;
  button.addEventListener('click', async () => {
    try {
      await navigator.clipboard.writeText(code.textContent);
      button.querySelector('use').setAttribute('href', '#done');
      button.classList.add('copied');
      notify('コマンドをコピーしました');
      clearTimeout(reset);
      reset = setTimeout(() => {
        button.classList.remove('copied');
        button.querySelector('use').setAttribute('href', '#copy');
      }, 2000);
    } catch {
      const range = document.createRange();
      range.selectNodeContents(code);
      const selection = getSelection();
      selection.removeAllRanges();
      selection.addRange(range);
      notify('コマンドを選択しました。手動でコピーしてください。');
    }
  });
  row.append(button);
});
