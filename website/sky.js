'use strict';

// A painted luminance map and ordered dithering keep the cloud pixels the same
// size on every screen. The CSS poster remains visible for offline file previews.
const updateSky = (() => {
  const sky = document.querySelector('.sky');
  const canvas = sky.querySelector('canvas');
  const context = canvas.getContext('2d', { willReadFrequently: true });
  const map = new Image();
  const bayer = [0, 8, 2, 10, 12, 4, 14, 6, 3, 11, 1, 9, 15, 7, 13, 5];
  const palettes = [
    [[51, 88, 166], [87, 122, 191], [131, 155, 199], [187, 194, 206]],
    [[23, 26, 66], [61, 61, 100], [104, 88, 123], [155, 129, 145]],
    [[6, 13, 29], [16, 30, 57], [29, 45, 73], [46, 64, 94]],
  ];
  let light = 0;
  let frame;
  let tones;

  function paint() {
    const from = light < 1 ? 0 : 1;
    const palette = palettes[from].map((rgb, index) => rgb.map((value, channel) =>
      Math.round(value + (palettes[from + 1][index][channel] - value) * (light - from))
    ));
    for (let i = 0; i < tones.length; i++) {
      const rgb = palette[tones[i]];
      frame.data[4 * i] = rgb[0];
      frame.data[4 * i + 1] = rgb[1];
      frame.data[4 * i + 2] = rgb[2];
    }
    context.putImageData(frame, 0, 0);
  }

  function resize() {
    const width = canvas.width = Math.ceil(canvas.clientWidth / 3);
    const height = canvas.height = Math.ceil(canvas.clientHeight / 3);
    if (!width || !height) return;
    // Match the poster's `left center / cover` crop before sampling pixels.
    const scale = Math.max(width / map.naturalWidth, height / map.naturalHeight);
    const paintWidth = map.naturalWidth * scale;
    const paintHeight = map.naturalHeight * scale;
    context.drawImage(map, 0, 0, map.naturalWidth, map.naturalHeight,
      0, (height - paintHeight) / 2, paintWidth, paintHeight);
    frame = context.getImageData(0, 0, width, height);
    tones = new Uint8Array(width * height);
    for (let y = 0; y < height; y++) {
      for (let x = 0; x < width; x++) {
        const i = y * width + x;
        const threshold = (bayer[(y % 4) * 4 + x % 4] + .5) / 16;
        tones[i] = Math.floor(frame.data[4 * i] / 85 + threshold);
      }
    }
    sky.style.removeProperty('--dusk');
    paint();
  }

  if (context && location.protocol !== 'file:') {
    map.onload = () => new ResizeObserver(resize).observe(sky);
    map.src = 'assets/sky-depth.webp';
  }
  return time => {
    const next = Math.round(time * 64) / 64;
    if (light === next) return;
    light = next;
    if (frame) paint();
    else sky.style.setProperty('--dusk', light / 2);
    sky.style.setProperty('--night', Math.max(0, light - 1));
  };
})();
