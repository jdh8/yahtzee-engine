# yahtzee-web

Play Yahtzee in the browser with the [yahtzee-engine](..) optimal solver
at your side.  The whole game runs client-side as WebAssembly; there is
no server.

## Build

You need the `wasm32-unknown-unknown` target and a `wasm-bindgen` CLI
whose version matches the `wasm-bindgen` crate in `Cargo.lock`:

```console
rustup target add wasm32-unknown-unknown          # once; or distro pkg (below)
cargo install wasm-bindgen-cli                    # once; match Cargo.lock

cargo build --release --target wasm32-unknown-unknown
wasm-bindgen target/wasm32-unknown-unknown/release/yahtzee_web.wasm \
    --out-dir pkg --target web                      # writes ./pkg/
```

`wasm-pack build --target web` (`cargo install wasm-pack`) collapses both
steps into one command and picks a matching `wasm-bindgen` for you, if
you prefer it.

Optionally precompute the solver table so the advisor loads instantly
instead of solving in the browser on first visit (deploy does this):

```console
cargo run --release --features parallel --example dump > solver.bin
gzip -9 solver.bin                                # writes ./solver.bin.gz
```

Without it the worker falls back to building the table tier by tier, as
before — the game is playable throughout either way.

Notes:

- `.cargo/config.toml` clears a global `-Ctarget-cpu=native` for the wasm
  build.  Left in place, that flag (harmless on native builds, meaningless
  for wasm) corrupts the module's target features and `wasm-bindgen` then
  fails with `failed to find intrinsics to enable "clone_ref"`.
- `getrandom = { features = ["wasm_js"] }` in `Cargo.toml` names
  getrandom's browser backend so the wasm target compiles — we never call
  it (the RNG is seeded from JS), but the crate still has to name a
  backend.
- Distro-packaged (non-rustup) Rust can't `rustup target add`; install
  the target's std via the package manager instead — on Fedora,
  `sudo dnf install rust-std-static-wasm32-unknown-unknown` — or use a
  rustup toolchain.

## Play

Serve this directory over HTTP — ES modules and wasm won't load from
`file://`:

```console
python3 -m http.server
# open http://localhost:8000/
```

Click dice to hold them between rolls (or press `1`–`5`), `r` to roll,
and score by clicking an open row on the card.

Pick an opponent from the header menu: **Solo** (just you and the advisor),
**2 Players** (hotseat, pass-and-play), or the computer at **Easy** (the
heuristic bot) or **Hard** (the exact solver — perfect play).  Solo is the
default; the choice sticks across visits.

Click `Advisor` (or press `h`) for the exact solver's read on every
decision: each keep and category with its expected final score, the
optimal pick highlighted.  A web worker loads the precomputed
optimal-play table (`solver.bin.gz`, shipped by deploy) in the
background; where that blob is absent it computes the table instead and
the button counts up `n/14`.  Either way the game is playable
immediately.

## Deploy

`pkg/`, `index.html`, `app.js`, `worker.js`, `style.css`, and the
precomputed `solver.bin.gz` (see Build) are all static — push them to
GitHub Pages or any static host.  The Pages workflow builds and stages
them for you on push to `main`.

## Test

The game logic and the advice ranking are native-testable without a
browser:

```console
cargo test
```

`test.html` is a headless smoke page for the wasm wiring itself: serve
the directory and load it — it plays a full game, waits for the worker
to build the table, asks for advice, and prints `PASS`.
