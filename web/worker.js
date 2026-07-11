// The solver worker: builds the optimal-play table tier by tier (about
// fourteen progress ticks), then answers advice queries and the Optimal
// bot's move queries against it.  The main thread stays free the whole
// time — the game never waits on this.
import init, { WebSolver } from './pkg/yahtzee_web.js';

let solver = null;
let pending = null; // the latest message received while still building

onmessage = (e) => {
  if (solver) reply(e.data);
  else pending = e.data;
};

function reply(data) {
  if (data.botMove !== undefined) {
    postMessage({ type: 'botmove', move: solver.best_move(data.botMove) });
  } else {
    postMessage({ type: 'advice', query: data.query, rows: JSON.parse(solver.advise(data.query)) });
  }
}

await init();
const building = new WebSolver();
for (let p = 0; p < 1; ) {
  p = building.build_step();
  postMessage({ type: 'progress', p });
}
solver = building;
if (pending) reply(pending);
