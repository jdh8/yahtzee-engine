// Thin renderer over the wasm engine.  The engine validates every move and
// returns a full JSON snapshot per interaction, so this file only draws
// snapshots and forwards clicks.  The optimal-play advisor lives in a web
// worker (worker.js): the game is playable immediately while the worker
// builds the solver table, and the Advisor panel lights up when it's ready.
import init, { WebGame } from './pkg/yahtzee_web.js';

// Pip layout per face value, as cells of a 3×3 row-major grid.
const PIPS = {
  1: [4],
  2: [0, 8],
  3: [0, 4, 8],
  4: [0, 2, 6, 8],
  5: [0, 2, 4, 6, 8],
  6: [0, 2, 3, 5, 6, 8],
};

let game;
let state; // the snapshot currently on screen
let worker;
let solverProgress = 0; // 0..1, advisor usable at 1
let currentQuery = ''; // the decision the advice on screen must match

const id = (x) => document.getElementById(x);

// localStorage throws in storage-blocked browsers; a preference is not
// worth aborting startup over.
const store = {
  get(key) {
    try { return localStorage.getItem(key); } catch { return null; }
  },
  set(key, value) {
    try { localStorage.setItem(key, value); } catch { /* keep playing */ }
  },
};

async function main() {
  await init();
  worker = new Worker('./worker.js', { type: 'module' });
  worker.onmessage = (e) => {
    if (e.data.type === 'progress') {
      solverProgress = e.data.p;
      updateHintButton();
      // The last tick flips the advisor live; ask about the current spot.
      if (solverProgress >= 1) requestAdvice();
      else renderHint(null);
    } else if (e.data.type === 'advice' && e.data.query === currentQuery) {
      renderHint(e.data.rows);
    }
  };
  id('roll').onclick = () => act('roll');
  id('newgame').onclick = newGame;
  const toggleLog = () => {
    document.body.classList.toggle('log-hidden');
    updateLogButton();
  };
  id('logtoggle').onclick = toggleLog;
  // The advisor starts hidden: it is a study aid, not part of the game.
  // The preference sticks across visits.
  const toggleHint = () => {
    const hidden = id('hint').hidden = !id('hint').hidden;
    store.set('advisor', hidden ? 'hidden' : 'shown');
    updateHintButton();
    requestAdvice();
  };
  id('hinttoggle').onclick = toggleHint;
  id('hint').hidden = store.get('advisor') !== 'shown';
  document.addEventListener('keydown', (e) => {
    if (e.metaKey || e.ctrlKey) return;
    if (e.key === 'r') act('roll');
    if (e.key >= '1' && e.key <= '5') act('toggle_hold', Number(e.key) - 1);
    if (e.key === 'h') toggleHint();
    if (e.key === 'l') toggleLog();
  });
  updateHintButton();
  updateLogButton();
  newGame();
}

function newGame() {
  const seed = String(Math.floor(Math.random() * 2 ** 53));
  if (game) {
    state = JSON.parse(game.new_game(seed));
  } else {
    game = new WebGame(seed);
    state = JSON.parse(game.snapshot());
  }
  render();
  requestAdvice();
}

/** Applies one engine method and redraws.  Illegal clicks are no-ops:
 *  the engine returns the unchanged snapshot. */
function act(method, ...args) {
  if (!game) return;
  state = JSON.parse(game[method](...args));
  render();
  requestAdvice();
}

function updateLogButton() {
  id('logtoggle').textContent =
    document.body.classList.contains('log-hidden') ? 'Log' : 'Hide log';
}

function updateHintButton() {
  const label = solverProgress < 1
    ? `Advisor (${Math.round(solverProgress * 14)}/14…)`
    : 'Advisor';
  id('hinttoggle').textContent = (id('hint').hidden ? '' : '✓ ') + label;
}

function requestAdvice() {
  currentQuery = game.solver_query();
  if (id('hint').hidden) return;
  renderHint(null);
  if (currentQuery && solverProgress >= 1) {
    worker.postMessage({ query: currentQuery });
  }
}

function render() {
  const s = state;
  id('score').textContent = s.game_over
    ? `Final score ${s.total}`
    : `Turn ${s.turn}/13 · Total ${s.total}`;
  id('banner').textContent = s.game_over ? `Game over — ${s.total} points!` : '';

  const roll = id('roll');
  roll.textContent = `Roll (${s.rolls_left} left)`;
  roll.disabled = s.game_over || s.rolls_left === 0;

  renderDice(s);
  renderCard(s);

  const log = id('log');
  log.replaceChildren(el('h2', {}, 'Log'));
  for (const line of s.log) log.append(el('div', {}, line));
  log.scrollTop = log.scrollHeight;
}

function renderDice(s) {
  const tray = id('dice');
  tray.replaceChildren();
  s.dice.forEach((die, i) => {
    if (!s.rolled) {
      tray.append(el('div', { className: 'die slot' }));
      return;
    }
    const canHold = !s.game_over && s.rolls_left > 0;
    const node = el('div', {
      className: 'die' + (die.held ? ' held' : '') + (canHold ? ' clickable' : ''),
      title: canHold ? `Hold/release (${i + 1})` : '',
    });
    for (let cell = 0; cell < 9; cell++) {
      const c = el('div', { className: 'cell' });
      if (PIPS[die.value].includes(cell)) c.append(el('div', { className: 'pip' }));
      node.append(c);
    }
    if (canHold) node.onclick = () => act('toggle_hold', i);
    tray.append(node);
  });
}

function renderCard(s) {
  const card = id('card');
  card.replaceChildren();
  const row = (r) => {
    const right = r.score !== null
      ? el('span', { className: 'val' }, String(r.score))
      : el('span', { className: 'pot' }, r.potential === null ? '—' : String(r.potential));
    const node = el('div', { className: 'srow' }, el('span', {}, r.label), right);
    if (r.score === null && r.potential !== null && !s.game_over) {
      node.classList.add('clickable');
      node.title = `Score ${r.label} for ${r.potential}`;
      node.onclick = () => act('score', r.id);
    }
    return node;
  };
  for (const r of s.scorecard.slice(0, 6)) card.append(row(r));
  card.append(el('div', { className: 'srow rule' },
    el('span', {}, 'Upper section'),
    el('span', {}, `${s.upper_total} / 63 (+${s.upper_bonus || 35} bonus)`)));
  for (const r of s.scorecard.slice(6)) card.append(row(r));
  card.append(el('div', { className: 'srow rule' },
    el('span', {}, 'Yahtzee bonuses'),
    el('span', {}, `${s.yahtzee_bonuses} × 100`)));
  card.append(el('div', { className: 'srow rule grand' },
    el('span', {}, 'Total'),
    el('span', {}, String(s.total))));
}

function renderHint(rows) {
  const hint = id('hint');
  if (hint.hidden) return;
  hint.replaceChildren(el('h2', {}, 'Advisor'));
  if (solverProgress < 1) {
    hint.append(el('p', { className: 'hint-note' },
      `Solving the whole game in the background… ${Math.round(solverProgress * 14)}/14`));
    return;
  }
  if (!currentQuery) {
    hint.append(el('p', { className: 'hint-note' },
      state && state.game_over ? 'The game is over.' : 'Roll first.'));
    return;
  }
  if (!rows) {
    hint.append(el('p', { className: 'hint-note' }, 'Thinking…'));
    return;
  }
  hint.append(el('div', { className: 'hint-row hint-head' },
    el('span', {}, 'Action'), el('span', {}, 'Expected final score')));
  for (const r of rows) {
    // The solver reports expected FURTHER points; add what's already
    // banked so the column really is the expected final score.
    hint.append(el('div', { className: 'hint-row' + (r.recommended ? ' best' : '') },
      el('span', {}, r.action), el('span', {}, (state.total + r.ev).toFixed(1))));
  }
}

function el(tag, props = {}, ...children) {
  const node = Object.assign(document.createElement(tag), props);
  node.append(...children);
  return node;
}

main();
