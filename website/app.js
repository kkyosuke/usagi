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
const previous = select('#previous');
const count = select('#step-count');
const next = select('#next');
let current = 0;
function showStep(index) {
  current = index;
  steps.forEach((step, i) => {
    const active = i === current;
    step.setAttribute('aria-pressed', String(active));
    step.parentElement.classList.toggle('active', active);
    document.getElementById(step.getAttribute('aria-controls')).hidden = !active;
  });
  count.textContent = (current + 1) + ' / ' + steps.length;
  previous.disabled = current === 0;
  next.querySelector('span').textContent = current === steps.length - 1 ? '最初に戻る' : '次の操作';
}
function bindChoices(buttons, choose) {
  buttons.forEach((button, index) => {
    button.addEventListener('click', () => choose(index));
    button.addEventListener('keydown', (event) => {
      if (event.altKey || event.metaKey || event.ctrlKey) return;
      const offset = { ArrowLeft: -1, ArrowRight: 1 }[event.key];
      if (!offset) return;
      event.preventDefault();
      const target = (index + offset + buttons.length) % buttons.length;
      choose(target);
      buttons[target].focus({ preventScroll: true });
    });
  });
}
bindChoices(steps, showStep);
previous.addEventListener('click', () => {
  showStep(current - 1);
  if (previous.disabled) next.focus({ preventScroll: true });
});
next.addEventListener('click', () => showStep((current + 1) % steps.length));
select('.watch').addEventListener('click', () => showStep(0));
showStep(0);

const gardenImage = select('#garden-img');
const zoom = select('#zoom');
const zoomImage = zoom.querySelector('img');
const views = [...document.querySelectorAll('[data-view]')];
const motion = select('#motion');
const zoomMotion = select('#zoom-motion');
const pan = select('#zoom .pan');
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
let viewIndex = 0;
let animated = !quiet.matches;

function syncZoom() {
  zoomImage.src = gardenImage.src;
  zoomImage.alt = gardenImage.alt;
  select('#zoom-name').textContent = views[viewIndex].textContent;
  zoomMotion.hidden = motion.hidden;
  zoomMotion.textContent = motion.textContent;
}

function showGarden(index) {
  viewIndex = index;
  views.forEach((button, i) => button.setAttribute('aria-pressed', String(i === index)));
  const name = views[index].dataset.view;
  const item = gallery[name];
  gardenImage.alt = item.alt;
  gardenImage.src = name === 'ascii' && !animated ? './assets/session-garden.png' : item.src;
  caption.textContent = item.label;
  motion.hidden = name !== 'ascii';
  motion.textContent = animated ? '静止画に切り替え' : 'アニメーションを再生';
  if (zoom.open) syncZoom();
}

bindChoices(views, showGarden);
for (const button of [motion, zoomMotion]) {
  button.addEventListener('click', () => {
    animated = !animated;
    showGarden(viewIndex);
  });
}
quiet.addEventListener('change', () => {
  animated = !quiet.matches;
  if (!motion.hidden) showGarden(viewIndex);
});

function expand() {
  syncZoom();
  zoom.showModal();
  pan.scrollLeft = 0;
}
function changeView(delta) {
  showGarden((viewIndex + delta + views.length) % views.length);
  pan.scrollLeft = 0;
}
select('#expand-garden').addEventListener('click', expand);
select('.shot').addEventListener('click', expand);
select('#last-view').addEventListener('click', () => changeView(-1));
select('#next-view').addEventListener('click', () => changeView(1));
select('#close-zoom').addEventListener('click', () => zoom.close());
zoom.addEventListener('keydown', (event) => {
  // Keep native horizontal scrolling when viewing a wide screenshot.
  if (event.target === pan || event.altKey || event.metaKey || event.ctrlKey) return;
  if (event.key === 'ArrowLeft' || event.key === 'ArrowRight') {
    event.preventDefault();
    changeView(event.key === 'ArrowRight' ? 1 : -1);
    if (event.target.hidden) select('#next-view').focus();
  }
});
zoom.addEventListener('click', (event) => {
  if (event.target === zoom) zoom.close();
});
zoom.addEventListener('close', () => zoomImage.removeAttribute('src'));

const copyStatus = select('#status');
let timer;
function notify(message) {
  clearTimeout(timer);
  copyStatus.textContent = message;
  timer = setTimeout(() => { copyStatus.textContent = ''; }, 2700);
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
