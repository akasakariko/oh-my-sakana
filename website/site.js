'use strict';

const nav = document.querySelector('#main-nav');
const toggle = document.querySelector('#toggle');
const docs = nav.querySelector('details');
const header = document.querySelector('.header');
const intro = document.querySelector('.intro');
const demo = document.querySelector('#demo');
const features = document.querySelector('#features');
const faq = document.querySelector('#faq');
const join = document.querySelector('#install');
const scenes = [...document.querySelectorAll('[data-scene]')];
const stacked = matchMedia('(max-width: 900px), (max-height: 640px)');

function setMenu(open) {
  toggle.setAttribute('aria-expanded', String(open));
  nav.classList.toggle('visible', open);
  if (open) nav.querySelector('a').focus();
  else docs.open = false;
}

toggle.addEventListener('click', () => setMenu(!nav.classList.contains('visible')));
document.addEventListener('keydown', (event) => {
  if (event.key !== 'Escape') return;
  if (docs.open) {
    docs.open = false;
    docs.querySelector('summary').focus();
  } else if (nav.classList.contains('visible')) {
    setMenu(false);
    toggle.focus();
  }
});
document.addEventListener('click', (event) => {
  if (toggle.contains(event.target)) return;
  if (!nav.contains(event.target) || event.target.closest('a')) setMenu(false);
});
document.addEventListener('focusin', (event) => {
  if (!docs.contains(event.target)) docs.open = false;
  if (!nav.contains(event.target) && event.target !== toggle) setMenu(false);
});
matchMedia('(max-width: 760px)').addEventListener('change', () => setMenu(false));

// The terminal plays recorded output only. Never interpret its text as HTML or shell input.
const sceneButtons = document.querySelectorAll('[data-clip]');
const playback = document.querySelector('#playback');
const timeline = document.querySelector('#timeline');
const counter = document.querySelector('#counter');
const output = document.querySelector('#output');
const chapters = document.querySelector('.chapters');
const steps = {
  plan: [['Prompt', 0], ['Read files', 6192], ['Review plan', 9428]],
  goal: [['Prompt', 0], ['Failure', 5616], ['Patch', 8125], ['Result', 12149]],
  learn: [['Prompt', 0], ['Proposal', 3259], ['Saved rule', 6081]],
  exec: [['Command', 0], ['Test names', 7989], ['Event log', 10069]],
};
const command = document.querySelector('#command');
const reducedMotion = matchMedia('(prefers-reduced-motion: reduce)');
const requestedClip = new URLSearchParams(location.search).get('demo');
let preview = true;
let clip;
let frame;
let animation;
let lastTick;
let chapter;

function paint(next) {
  if (frame === next) return;
  // A frame contains a timestamp followed by one index per terminal row.
  for (let i = 1; i < next.length; i++) {
    if (frame && frame[i] === next[i]) continue;
    const cells = clip.rows[next[i]];
    const row = document.createElement('span');
    for (let j = 0; j < cells.length; j += 2) {
      const run = document.createElement('span');
      run.className = cells[j];
      run.textContent = cells[j + 1];
      row.append(run);
    }
    if (row.textContent.includes('────')) row.className = 'terminal-rule';
    if (output.children[i - 1]) output.children[i - 1].replaceWith(row);
    else output.append(row);
  }
  frame = next;
}

function clock(ms) {
  const seconds = Math.floor(ms / 1000);
  return Math.floor(seconds / 60) + ':' + String(seconds % 60).padStart(2, '0');
}

function seek(ms) {
  timeline.value = ms;
  const position = timeline.valueAsNumber;
  const time = clock(position) + ' / ' + clock(timeline.max);
  if (counter.textContent !== time) {
    counter.textContent = time;
    timeline.setAttribute('aria-valuetext', time);
  }
  timeline.style.setProperty('--played', (100 * position / timeline.max) + '%');
  const next = clip.frames.findLast(item => item[0] <= position);
  if (next === frame) return;
  const marker = Array.from(chapters.children).findLast(button => Number(button.value) <= position);
  if (marker !== chapter) {
    chapter?.removeAttribute('aria-current');
    chapter = marker;
    chapter.setAttribute('aria-current', 'step');
  }
  paint(next);
}

function setPlayback(label) {
  playback.querySelector('use').setAttribute('href', '#' + label.toLowerCase());
  playback.querySelector('span').textContent = label;
  playback.setAttribute('aria-label', label + ' recording');
}

function pause() {
  cancelAnimationFrame(animation);
  animation = null;
  setPlayback(timeline.value === timeline.max ? 'Replay' : 'Play');
}

function tick(now) {
  seek(timeline.valueAsNumber + Math.max(0, now - lastTick));
  lastTick = now;
  if (timeline.value === timeline.max) pause();
  else animation = requestAnimationFrame(tick);
}

function play() {
  if (timeline.value === timeline.max) seek(0);
  output.parentElement.scrollTop = 0;
  setPlayback('Pause');
  lastTick = performance.now();
  animation = requestAnimationFrame(tick);
}

function showScene(name, poster = false) {
  clip = omsRecordings[name];
  frame = null;
  timeline.max = clip.frames.at(-1)[0];
  scenes.forEach(scene => scene.classList.toggle('current', scene.dataset.scene === name));
  sceneButtons.forEach(button => {
    button.setAttribute('aria-pressed', String(button.dataset.clip === name));
  });
  chapters.replaceChildren(...steps[name].map(([label, time], index) => {
    const jump = document.createElement('button');
    jump.value = time;
    jump.textContent = label;
    const destination = index === 0 ? clip.frames[clip.poster][0] : time;
    jump.title = 'Jump to ' + label.toLowerCase() + ' · ' + clock(destination);
    jump.addEventListener('click', () => {
      seek(destination);
      output.parentElement.scrollTop = 0;
      pause();
    });
    return jump;
  }));
  document.querySelector('#session-title').textContent = (name === 'exec' ? 'bash' : 'oms') + ' — parser';
  command.textContent = clip.command;
  output.replaceChildren();
  seek(poster ? clip.frames[clip.poster][0] : reducedMotion.matches ? timeline.max : 0);
  pause();
  if (!poster && !reducedMotion.matches) play();
}

function shareClip(name) {
  if (location.protocol === 'file:') return;
  const url = new URL(location.href);
  url.searchParams.set('demo', name);
  url.hash = 'demo';
  history.replaceState(null, '', url);
}

function selectClip(name, jumpToDemo = false) {
  preview = false;
  showScene(name);
  // Keep the story and the sticky terminal in sync, including on deep links.
  if (!stacked.matches) {
    const scene = document.querySelector('.scenes .current').getBoundingClientRect();
    const offset = Math.max(demo.getBoundingClientRect().top, scene.top + (scene.height - innerHeight) / 2);
    scrollBy({ top: offset, behavior: 'instant' });
  } else if (jumpToDemo) {
    demo.scrollIntoView({ behavior: 'instant' });
  }
  shareClip(name);
}

sceneButtons.forEach(button => {
  button.addEventListener('click', () => selectClip(button.dataset.clip));
});
document.querySelectorAll('[data-watch]').forEach(link => {
  link.addEventListener('click', event => {
    if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    event.preventDefault();
    selectClip(link.dataset.watch, true);
  });
});
playback.addEventListener('click', () => animation == null ? play() : pause());
timeline.addEventListener('input', () => {
  seek(timeline.valueAsNumber);
  pause();
});
timeline.addEventListener('keydown', event => {
  if (event.key !== 'ArrowLeft' && event.key !== 'ArrowRight') return;
  event.preventDefault();
  seek(timeline.valueAsNumber + (event.key === 'ArrowLeft' ? -500 : 500));
  pause();
});
document.addEventListener('visibilitychange', () => {
  if (document.hidden && animation != null) pause();
});
const player = document.querySelector('.player');
const terminal = document.querySelector('#screen');
const theater = document.querySelector('#theater');
const expand = document.querySelector('#expand-player');

// The background follows the sections, not a fixed page height: opening an
// answer or rotating the phone changes where night ends and dawn starts.
const fraction = value => Math.max(0, Math.min(1, value));
let scrollFrame;
function syncPage() {
  scrollFrame = null;
  const height = innerHeight;
  const story = demo.getBoundingClientRect();
  const overview = features.getBoundingClientRect().top;
  const questions = faq.getBoundingClientRect().top;
  const dawn = join.getBoundingClientRect().top;
  const compact = scrollY > 76;
  header.classList.toggle('compact', compact);
  header.classList.toggle('dark', compact && overview < .5 * height);
  const progress = reducedMotion.matches ? 0 : fraction(scrollY / (height * .72));
  intro.style.transform = `translateY(${progress * 20}vh)`;
  intro.style.opacity = 1 - progress;
  const dusk = fraction(1 - (overview - height * .5) / (.72 * story.height));
  const night = fraction(1 - questions / height);
  updateSky((dusk + night) * fraction(dawn / height));

  if (theater.open) return;
  if (story.top >= height * .72 || story.bottom <= height * .25) {
    if (animation != null) pause();
    return;
  }
  const scene = stacked.matches ? document.querySelector('.scenes .current') :
    scenes.find(item => item.getBoundingClientRect().bottom > height * .5) || scenes.at(-1);
  const name = scene.dataset.scene;
  if (preview || clip !== omsRecordings[name]) {
    preview = false;
    showScene(name);
    if (location.hash === '#demo') shareClip(name);
  }
}
function scheduleSync() {
  if (scrollFrame == null) scrollFrame = requestAnimationFrame(syncPage);
}
window.addEventListener('scroll', scheduleSync, { passive: true });
window.addEventListener('resize', scheduleSync);
reducedMotion.addEventListener('change', () => {
  if (reducedMotion.matches) pause();
  scheduleSync();
});
new ResizeObserver(scheduleSync).observe(document.body);
showScene('plan', true);
window.addEventListener('load', () => {
  if (location.hash === '#demo' && Object.hasOwn(omsRecordings, requestedClip)) {
    selectClip(requestedClip, true);
  }
  scheduleSync();
});

function setExpanded(open) {
  expand.querySelector('use').setAttribute('href', open ? '#shrink' : '#expand');
  expand.setAttribute('aria-label', open ? 'Shrink recording' : 'Expand recording');
  player.style.height = open ? player.offsetHeight + 'px' : '';
  output.parentElement.scrollTop = 0;
  (open ? theater : player).prepend(terminal);
  toast.textContent = '';
  (open ? theater : document.body).append(toast);
}
expand.addEventListener('click', () => {
  if (theater.open) return theater.close();
  setExpanded(true);
  theater.showModal();
});
theater.addEventListener('close', () => {
  setExpanded(false);
  expand.focus({ preventScroll: true });
});
theater.addEventListener('click', event => {
  if (event.target === theater) theater.close();
});

const installation = document.querySelector('#installation');
const setup = document.querySelector('#setup');
document.querySelectorAll('.install-link').forEach(link => {
  link.addEventListener('click', event => {
    if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    event.preventDefault();
    setup.append(toast);
    setup.showModal();
    setup.scrollTop = 0;
  });
});
setup.addEventListener('close', () => {
  toast.textContent = '';
  document.body.append(toast);
});
setup.addEventListener('click', event => {
  if (event.target !== setup) return;
  const { left, right, top, bottom } = setup.getBoundingClientRect();
  if (event.clientX < left || event.clientX > right || event.clientY < top || event.clientY > bottom) setup.close();
});
const requirements = document.querySelector('#requirements');
const platforms = document.querySelectorAll('.platforms button');
const installers = [
  [installation.textContent, requirements.textContent],
  [
    'irm https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.ps1 | iex',
    'Run in PowerShell on x86_64 Windows. Add the installation directory printed by the installer to your PATH.',
  ],
  [
    'cargo install --git https://github.com/akasakariko/oh-my-sakana.git --branch main --locked sakanacode',
    'Requires Git, stable Rust with Cargo, and a C/C++ toolchain. Run the command again to update.',
  ],
];

function selectPlatform(index) {
  platforms.forEach((button, i) => button.setAttribute('aria-pressed', String(i === index)));
  [installation.textContent, requirements.textContent] = installers[index];
}
platforms.forEach((button, i) => button.addEventListener('click', () => selectPlatform(i)));
if (navigator.platform.startsWith('Win')) selectPlatform(1);

const toast = document.querySelector('.toast');
let toastTimer;
for (const button of document.querySelectorAll('[data-copy]')) {
  button.addEventListener('click', async () => {
    const source = document.getElementById(button.dataset.copy);
    const icon = button.querySelector('use');
    let copied = false;
    try {
      await navigator.clipboard.writeText(source.textContent);
      copied = true;
    } catch {
      // Leave the text selected if clipboard access is blocked.
      const selection = window.getSelection();
      selection.selectAllChildren(source);
      copied = document.execCommand('copy');
      if (copied) selection.removeAllRanges();
    }
    if (copied) {
      icon.setAttribute('href', '#check');
      setTimeout(() => icon.setAttribute('href', '#copy'), 1800);
    }
    toast.textContent = copied ? 'Command copied' : 'Select Copy to copy the highlighted text.';
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => { toast.textContent = ''; }, 2000);
  });
}
