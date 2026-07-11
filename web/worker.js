// The solver worker: builds the optimal-play table tier by tier (about
// fourteen progress ticks), then answers advice queries against it.  The
// main thread stays free the whole time — the game never waits on this.
import init, { WebSolver } from './pkg/yahtzee_web.js';

let solver = null;
let pending = null; // the latest query received while still building

onmessage = (e) => {
  if (solver) reply(e.data.query);
  else pending = e.data.query;
};

function reply(query) {
  postMessage({ type: 'advice', query, rows: JSON.parse(solver.advise(query)) });
}

await init();
const building = new WebSolver();
for (let p = 0; p < 1; ) {
  p = building.build_step();
  postMessage({ type: 'progress', p });
}
solver = building;
if (pending) reply(pending);
