// Thin renderer over the wasm engine.  The engine validates every move and
// returns a full JSON snapshot per interaction, so this file only draws
// snapshots and forwards clicks.  The optimal-play advisor lives in a web
// worker (worker.js): the game is playable immediately while the worker
// builds the solver table, and the Advisor panel lights up when it's ready.
//
// Modes: solo, hotseat two-player, and human-vs-bot (easy/hard).  Both bots
// animate their turn move by move via playBotTurn: the Optimal bot asks the
// worker for each move, the Easy bot decides in-process (`heuristic_move`).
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
let mode = 'solo';
let worker;
let solverProgress = 0; // 0..1, advisor usable at 1
let currentQuery = ''; // the decision the advice on screen must match
let botMoveResolve = null; // resolves the worker's reply during a bot turn
let botRunning = false; // a playBotTurn loop is in flight
let botPending = false; // a bot turn is waiting on the solver table

const id = (x) => document.getElementById(x);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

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
      if (solverProgress >= 1) {
        requestAdvice();
        if (botPending) playBotTurn();
      } else {
        renderHint(null);
        if (botPending) render(); // refresh the "building n/14" status
      }
    } else if (e.data.type === 'advice' && e.data.query === currentQuery) {
      renderHint(e.data.rows);
    } else if (e.data.type === 'botmove' && botMoveResolve) {
      const resolve = botMoveResolve;
      botMoveResolve = null;
      resolve(e.data.move);
    }
  };
  id('roll').onclick = () => act('roll');
  id('newgame').onclick = newGame;
  mode = store.get('mode') || 'solo';
  id('mode').value = mode;
  id('mode').onchange = () => {
    mode = id('mode').value;
    store.set('mode', mode);
    newGame();
  };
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
  botPending = false;
  if (game) {
    state = JSON.parse(game.new_game(seed, mode));
  } else {
    game = new WebGame(seed, mode);
    state = JSON.parse(game.snapshot());
  }
  render();
  requestAdvice();
}

/** Applies one engine method and redraws.  Illegal clicks are no-ops: the
 *  engine returns the unchanged snapshot.  If the move hands the turn to the
 *  Optimal bot, drive its turn. */
function act(method, ...args) {
  if (!game) return;
  state = JSON.parse(game[method](...args));
  render();
  requestAdvice();
  if (game.is_bot_turn()) playBotTurn();
}

/** Drives a bot's whole turn, one roll and one decision at a time: the
 *  Optimal bot asks the worker (waiting for the solver table if it is still
 *  building), the Easy bot decides in-process. */
async function playBotTurn() {
  if (botRunning || !game.is_bot_turn()) return;
  // Only the Optimal bot needs the worker's solver table; the Easy bot
  // decides in-process, so it can play before the table is built.
  if (mode === 'hard' && solverProgress < 1) {
    botPending = true;
    render();
    return;
  }
  botRunning = true;
  botPending = false;
  try {
    while (game.is_bot_turn()) {
      state = JSON.parse(game.bot_roll());
      render();
      await sleep(600);
      // Optimal bot asks the worker; Easy bot decides locally.
      let move;
      if (mode === 'hard') {
        const query = game.bot_query();
        if (!query) break;
        move = await new Promise((resolve) => {
          botMoveResolve = resolve;
          worker.postMessage({ botMove: query });
        });
      } else {
        move = game.heuristic_move();
        if (!move) break;
      }
      // Keep the dice the bot just acted on, to freeze them on screen if this
      // move scores.
      const shownDice = state.dice;
      const next = JSON.parse(game.bot_apply(move));
      // A reroll clears the engine's dice; don't repaint the blank tray — the
      // old dice hold until the next roll, instead of flashing to empty slots.
      if (game.is_bot_turn()) { state = next; continue; }
      // A score ends the turn.  Freeze the scoring dice beside the freshly
      // filled card for a beat — shown but not holdable (`frozen`) — so the
      // human can read what the bot made, then clear to their own empty tray.
      state = { ...next, dice: shownDice, rolled: true, frozen: true };
      render();
      await sleep(1800);
      state = next;
      render();
    }
  } finally {
    botRunning = false;
  }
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

// Whose turn it is, phrased for the status line.
function turnOwner(s) {
  const label = s.cards[s.seat].label;
  if (label === 'Bot') {
    // Only the Optimal bot waits on the solver table; the Easy bot plays now.
    return mode === 'hard' && solverProgress < 1
      ? `Bot is thinking… (building ${Math.round(solverProgress * 14)}/14)`
      : 'Bot is playing…';
  }
  return label === 'You' ? 'Your turn' : `${label}'s turn`;
}

function statusLine(s) {
  const turn = `Turn ${s.turn}/13`;
  if (s.players === 1) return `${turn} · Total ${s.cards[0].total}`;
  return `${turnOwner(s)} · ${turn}`;
}

function finalLine(s) {
  if (s.players === 1) return `Final score ${s.cards[0].total}`;
  return `Final ${s.cards[0].total}–${s.cards[1].total}`;
}

function winnerText(s) {
  if (s.players === 1) return `Game over — ${s.cards[0].total} points!`;
  if (s.winner === null) return `Tie — ${s.cards[0].total} each!`;
  const label = s.cards[s.winner].label;
  const verb = label === 'You' ? 'You win' : `${label} wins`;
  return `${verb}, ${s.cards[s.winner].total}–${s.cards[1 - s.winner].total}!`;
}

function render() {
  const s = state;
  document.body.classList.toggle('two-player', s.players > 1);
  id('score').textContent = s.game_over ? finalLine(s) : statusLine(s);
  id('banner').textContent = s.game_over ? winnerText(s) : '';

  const roll = id('roll');
  roll.textContent = `Roll (${s.rolls_left} left)`;
  roll.disabled = !s.your_turn || s.rolls_left === 0 || s.frozen;

  renderDice(s);
  renderCards(s);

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
    const canHold = s.your_turn && s.rolls_left > 0 && !s.frozen;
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

function renderCards(s) {
  const cards = id('cards');
  cards.replaceChildren();
  s.cards.forEach((card, i) => {
    const box = el('section', { className: 'scorecard' });
    // Whose-turn / winner highlights only make sense with an opponent.
    if (s.players > 1) {
      if (!s.game_over && i === s.seat) box.classList.add('active');
      if (s.game_over && s.winner === i) box.classList.add('winner');
    }
    if (card.label) box.append(el('div', { className: 'cardname' }, card.label));
    renderRows(box, card, s);
    cards.append(box);
  });
}

function renderRows(box, card, s) {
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
  for (const r of card.scorecard.slice(0, 6)) box.append(row(r));
  box.append(el('div', { className: 'srow rule' },
    el('span', {}, 'Upper section'),
    el('span', {}, `${card.upper_total} / 63 (+${card.upper_bonus || 35} bonus)`)));
  for (const r of card.scorecard.slice(6)) box.append(row(r));
  box.append(el('div', { className: 'srow rule' },
    el('span', {}, 'Yahtzee bonuses'),
    el('span', {}, `${card.yahtzee_bonuses} × 100`)));
  box.append(el('div', { className: 'srow rule grand' },
    el('span', {}, 'Total'),
    el('span', {}, String(card.total))));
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
    const note = state && state.game_over ? 'The game is over.'
      : state && !state.your_turn ? 'Waiting for the other player…'
      : 'Roll first.';
    hint.append(el('p', { className: 'hint-note' }, note));
    return;
  }
  if (!rows) {
    hint.append(el('p', { className: 'hint-note' }, 'Thinking…'));
    return;
  }
  hint.append(el('div', { className: 'hint-row hint-head' },
    el('span', {}, 'Action'), el('span', {}, 'Expected final score')));
  const banked = state.cards[state.seat].total;
  for (const r of rows) {
    // The solver reports expected FURTHER points; add what's already
    // banked so the column really is the expected final score.
    hint.append(el('div', { className: 'hint-row' + (r.recommended ? ' best' : '') },
      el('span', {}, r.action), el('span', {}, (banked + r.ev).toFixed(1))));
  }
}

function el(tag, props = {}, ...children) {
  const node = Object.assign(document.createElement(tag), props);
  node.append(...children);
  return node;
}

main();
