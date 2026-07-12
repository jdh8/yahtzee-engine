// The solver worker: loads the precomputed optimal-play table (solver.bin.gz,
// a gzipped raw f64 array from `cargo run --example dump`), or builds it tier
// by tier (about fourteen progress ticks) when that blob is absent.  Either
// way it then answers advice queries and the Optimal bot's move queries.  The
// main thread stays free the whole time — the game never waits on this.
import init, { WebSolver } from './pkg/yahtzee_web.js';

// The precomputed table if it is served, else null so we fall back to solving.
// DecompressionStream is native; the .gz keeps the transfer ~4.5 MB.
// ponytail: ~4.5 MB gzipped f64s; byte-plane-shuffle the dump before gzip for
// ~3 MB (needs matching unshuffle in from_bytes) if the download proves heavy.
async function loadTable() {
  try {
    const res = await fetch('./solver.bin.gz');
    if (!res.ok) return null;
    const stream = res.body.pipeThrough(new DecompressionStream('gzip'));
    const bytes = new Uint8Array(await new Response(stream).arrayBuffer());
    return WebSolver.from_bytes(bytes) ?? null;
  } catch {
    return null; // missing blob or no DecompressionStream: build instead
  }
}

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
let ready = await loadTable();
if (ready) {
  postMessage({ type: 'progress', p: 1 });
} else {
  ready = new WebSolver();
  for (let p = 0; p < 1; ) {
    p = ready.build_step();
    postMessage({ type: 'progress', p });
  }
}
solver = ready;
if (pending) reply(pending);
