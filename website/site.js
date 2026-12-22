'use strict';

const nav = document.querySelector('#main-nav');
const toggle = document.querySelector('#toggle');
const docs = nav.querySelector('details');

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
matchMedia('(max-width: 1000px)').addEventListener('change', () => setMenu(false));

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
  const icon = document.querySelector('.scenes [aria-pressed=true] use');
  icon.setAttribute('href', '#' + label.toLowerCase());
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

function showScene(name, preview = false) {
  clip = omsRecordings[name];
  frame = null;
  timeline.max = clip.frames.at(-1)[0];
  sceneButtons.forEach(button => {
    button.setAttribute('aria-pressed', String(button.dataset.clip === name));
    button.querySelector('use').setAttribute('href', '#play');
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
  seek(!preview && reducedMotion.matches ? timeline.max : 0);
  pause();
  if (preview) paint(clip.frames.find(item => item[0] >= 4100));
  else if (!reducedMotion.matches) play();
}

function selectClip(name) {
  showScene(name);
  // Keep the selected recording shareable without reloading or moving focus.
  if (location.protocol === 'file:') return;
  const url = new URL(location.href);
  url.searchParams.set('demo', name);
  url.hash = 'demo';
  history.replaceState(null, '', url);
}

sceneButtons.forEach(button => {
  const recording = omsRecordings[button.dataset.clip];
  button.querySelector('.length').textContent = clock(recording.frames.at(-1)[0]);
  button.addEventListener('click', () => {
    if (recording !== clip) selectClip(button.dataset.clip);
    else playback.click();
  });
});
document.querySelectorAll('[data-watch]').forEach(link => {
  link.addEventListener('click', event => {
    if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    event.preventDefault();
    if (location.hash !== '#demo') location.hash = 'demo';
    else document.querySelector('#demo').scrollIntoView();
    selectClip(link.dataset.watch);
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
const requestedClip = new URLSearchParams(location.search).get('demo');
if (location.hash === '#demo' && Object.hasOwn(omsRecordings, requestedClip)) showScene(requestedClip);
else showScene('plan', true);

const player = document.querySelector('.player');
const terminal = document.querySelector('#screen');
const theater = document.querySelector('#theater');
const expand = document.querySelector('#expand-player');

function setExpanded(open) {
  expand.querySelector('use').setAttribute('href', open ? '#shrink' : '#expand');
  expand.setAttribute('aria-label', open ? 'Shrink recording' : 'Expand recording');
  player.style.height = open ? player.offsetHeight + 'px' : '';
  output.parentElement.scrollTop = 0;
  (open ? theater : player).append(terminal);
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
