// Terminal state for classic_layout.py, using the real xterm.js normal buffer.
// Supply the installed @xterm/headless module as the first argument.
const readline = require('node:readline');
const { Terminal } = require(process.argv[2]);
const term = new Terminal({
  cols: Number(process.argv[3]),
  rows: Number(process.argv[4]),
  scrollback: 2000,
  allowProposedApi: true,
});

async function run() {
  for await (const line of readline.createInterface({ input: process.stdin })) {
    const request = JSON.parse(line);
    if (request.bytes) {
      await new Promise(resolve => term.write(Buffer.from(request.bytes, 'base64'), resolve));
    }
    if (request.size) term.resize(...request.size);
    if (request.scroll !== undefined) term.scrollLines(request.scroll);
    const buffer = term.buffer.active;
    const row = i => buffer.getLine(i)?.translateToString(true).trim() ?? '';
    const rows = top => Array.from({ length: term.rows }, (_, i) => row(top + i));
    const fish = Array.from({ length: term.rows }, (_, i) =>
      buffer.getLine(buffer.baseY + i)?.translateToString(true) ?? ''
    ).find(text => ['><>', '<><'].includes(text.trim()));
    console.log(JSON.stringify({
      type: buffer.type,
      cursor: buffer.cursorY,
      column: buffer.cursorX,
      fishColumn: fish === undefined ? -1 : fish.length - fish.trimStart().length,
      base: buffer.baseY,
      viewport: buffer.viewportY,
      live: rows(buffer.baseY),
      visible: rows(buffer.viewportY),
      // On-demand, untrimmed visible columns from the emulator itself. Never
      // confuse its live cells at baseY with the user's scrolled viewport.
      ...(request.exactVisible ? {exactVisible: Array.from({length: term.rows}, (_, i) => {
        const line = buffer.getLine(buffer.viewportY + i);
        return [line?.isWrapped ?? false, line?.translateToString(false) ?? ''];
      })} : {}),
      history: Array.from({ length: buffer.baseY }, (_, i) => row(i)),
    }));
  }
}
run().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
