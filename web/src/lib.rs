//! Browser front end for yahtzee-engine.
//!
//! The rules already live in the engine — [`Game`] validates every move —
//! so this crate only swaps the terminal I/O of `examples/play.rs` for a
//! JSON snapshot plus one method per click: roll, toggle a hold, score a
//! category.  Dice get positions and hold flags here (the engine speaks
//! multisets); everything else is a straight projection of engine state.
//!
//! Two facades share the wasm module: [`WebGame`] runs the game on the
//! main thread, and [`WebSolver`] builds the optimal-play table inside a
//! web worker, one tier per [`build_step`](WebSolver::build_step), then
//! answers [`advise`](WebSolver::advise) queries against it.

use rand::rngs::StdRng;
use rand::{RngExt as _, SeedableRng};
use serde::{Deserialize, Serialize};
use wasm_bindgen::prelude::*;
use yahtzee_engine::{Category, Dice, Game, Keep, Phase, Solver, State, TurnAction};

/// Stable scorecard row ids the UI keys on.
const IDS: [&str; 13] = [
    "ones",
    "twos",
    "threes",
    "fours",
    "fives",
    "sixes",
    "three_kind",
    "four_kind",
    "full_house",
    "small_straight",
    "large_straight",
    "yahtzee",
    "chance",
];

fn category_id(category: Category) -> &'static str {
    IDS[category as usize]
}

fn category_from_id(id: &str) -> Option<Category> {
    let index = IDS.iter().position(|&candidate| candidate == id)?;
    Some(Category::ALL[index])
}

// ---------------------------------------------------------------------------
// JSON shapes
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct DieJson {
    value: u8,
    held: bool,
}

#[derive(Serialize)]
struct RowJson {
    id: &'static str,
    label: &'static str,
    score: Option<u8>,
    /// What the current dice would write in this open row, joker rules
    /// applied; [`None`] while unrolled, filled, or joker-forbidden.
    potential: Option<u8>,
}

#[derive(Serialize)]
struct Snapshot {
    /// The 1-based turn number, `1..=13`.
    turn: u8,
    rolls_left: u8,
    /// Whether dice are showing (false at the very start of a turn).
    rolled: bool,
    dice: Vec<DieJson>,
    scorecard: Vec<RowJson>,
    upper_total: u8,
    upper_bonus: u8,
    yahtzee_bonuses: u8,
    total: u16,
    game_over: bool,
    log: Vec<String>,
}

/// One decision point, sent from the main thread to the solver worker.
#[derive(Serialize, Deserialize)]
struct Query {
    state: usize,
    dice: String,
    rolls_left: u8,
}

#[derive(Serialize)]
struct AdviceRow {
    action: String,
    ev: f64,
    recommended: bool,
}

// ---------------------------------------------------------------------------
// The game, native-testable
// ---------------------------------------------------------------------------

/// A single-player game with positional dice, driven one click at a time.
struct Core {
    game: Game,
    rng: StdRng,
    /// Slot values from the last roll; meaningless until `rolled`.
    faces: [u8; 5],
    held: [bool; 5],
    rolled: bool,
    log: Vec<String>,
}

impl Core {
    fn new(seed: u64) -> Self {
        Self {
            game: Game::new(1),
            rng: StdRng::seed_from_u64(seed),
            faces: [1; 5],
            held: [false; 5],
            rolled: false,
            log: Vec::new(),
        }
    }

    fn dice(&self) -> Dice {
        Dice::from_faces(self.faces).expect("slots always hold valid faces")
    }

    fn kept(&self) -> Keep {
        let mut counts = [0u8; 6];
        for (i, &held) in self.held.iter().enumerate() {
            counts[usize::from(self.faces[i] - 1)] += u8::from(held);
        }
        Keep::from_counts(counts).expect("at most five held dice")
    }

    /// Rolls every unheld die.  A no-op unless the rules allow it.
    fn roll(&mut self) {
        if self.game.is_over() {
            return;
        }
        // Mid-turn the engine expects the hold declaration first.
        if self.game.phase() == Phase::AwaitingAction
            && self.game.act(TurnAction::Reroll(self.kept())).is_err()
        {
            return;
        }
        for i in 0..5 {
            if !self.held[i] {
                self.faces[i] = self.rng.random_range(1..=6);
            }
        }
        self.game.roll(self.dice()).expect("a roll is due");
        self.rolled = true;
        self.log.push(format!(
            "Turn {}: rolled {}",
            self.game.round() + 1,
            self.dice()
        ));
    }

    fn toggle_hold(&mut self, die: usize) {
        if die < 5 && self.rolled && self.game.rolls_left() > 0 && !self.game.is_over() {
            self.held[die] = !self.held[die];
        }
    }

    fn score(&mut self, id: &str) {
        let Some(category) = category_from_id(id) else {
            return;
        };
        if !self.rolled {
            return;
        }
        if let Ok(Some(delta)) = self.game.act(TurnAction::Score(category)) {
            let mut line = format!("{}: {} points", category.name(), delta.value);
            if delta.yahtzee_bonus {
                line.push_str(" (+100 Yahtzee bonus)");
            }
            if delta.upper_bonus {
                line.push_str(" (+35 upper bonus)");
            }
            self.log.push(line);
            self.held = [false; 5];
            self.rolled = false;
        }
    }

    fn snapshot(&self) -> Snapshot {
        let card = self.game.scorecard(0);
        let game_over = self.game.is_over();
        let dice = self.rolled.then(|| self.dice());
        let state = card.state();
        Snapshot {
            turn: self.game.round().min(12) + 1,
            rolls_left: self.game.rolls_left(),
            rolled: self.rolled,
            dice: (0..5)
                .map(|i| DieJson {
                    value: self.faces[i],
                    held: self.held[i],
                })
                .collect(),
            scorecard: Category::ALL
                .into_iter()
                .map(|category| RowJson {
                    id: category_id(category),
                    label: category.name(),
                    score: card.get(category),
                    potential: dice
                        .and_then(|dice| state.apply(category, dice))
                        .map(|delta| delta.value),
                })
                .collect(),
            upper_total: card.upper_subtotal(),
            upper_bonus: card.upper_bonus(),
            yahtzee_bonuses: card.yahtzee_bonuses(),
            total: card.total(),
            game_over,
            log: self.log.clone(),
        }
    }

    /// The current decision point for the solver worker, or [`None`]
    /// while there is nothing to advise on.
    fn query(&self) -> Option<Query> {
        (self.rolled && !self.game.is_over()).then(|| Query {
            state: self.game.scorecard(0).state().index(),
            dice: self.dice().to_string(),
            rolls_left: self.game.rolls_left(),
        })
    }
}

// ---------------------------------------------------------------------------
// Advice, native-testable
// ---------------------------------------------------------------------------

/// EV-ranked options for one decision: every keep and every legal
/// category, best first, the top row marked recommended.
fn advice(solver: &mut Solver, query: &Query) -> Vec<AdviceRow> {
    let Some(state) = State::from_index(query.state) else {
        return Vec::new();
    };
    let Ok(dice) = query.dice.parse::<Dice>() else {
        return Vec::new();
    };
    let mut rows: Vec<AdviceRow> = state
        .legal_categories(dice)
        .iter()
        .filter_map(|category| {
            let ev = solver.category_ev(state, dice, category)?;
            Some(AdviceRow {
                action: format!("score {}", category.name()),
                ev,
                recommended: false,
            })
        })
        .collect();
    if query.rolls_left > 0 {
        // Skip the full five-die keep: it is "score now" with extra steps.
        rows.extend(
            dice.keeps()
                .filter(|keep| keep.len() < 5)
                .filter_map(|keep| {
                    let ev = solver.keep_ev(state, dice, keep, query.rolls_left)?;
                    let action = if keep.is_empty() {
                        "reroll everything".to_owned()
                    } else {
                        format!("keep {keep}")
                    };
                    Some(AdviceRow {
                        action,
                        ev,
                        recommended: false,
                    })
                }),
        );
    }
    rows.sort_by(|a, b| b.ev.total_cmp(&a.ev));
    rows.truncate(6);
    if let Some(best) = rows.first_mut() {
        best.recommended = true;
    }
    rows
}

// ---------------------------------------------------------------------------
// wasm facades
// ---------------------------------------------------------------------------

/// The game, one JSON snapshot per interaction.
#[wasm_bindgen]
pub struct WebGame {
    core: Core,
}

#[wasm_bindgen]
impl WebGame {
    /// Starts a game from a decimal seed string (JS numbers lose u64
    /// precision, so the seed travels as text).
    #[wasm_bindgen(constructor)]
    #[must_use]
    pub fn new(seed: &str) -> Self {
        Self {
            core: Core::new(seed.parse().unwrap_or(0)),
        }
    }

    /// The current position as JSON.
    #[must_use]
    pub fn snapshot(&self) -> String {
        serde_json::to_string(&self.core.snapshot()).expect("snapshots serialize")
    }

    /// Rolls every unheld die and returns the fresh snapshot.
    pub fn roll(&mut self) -> String {
        self.core.roll();
        self.snapshot()
    }

    /// Toggles a hold on die `0..5` and returns the fresh snapshot.
    pub fn toggle_hold(&mut self, die: usize) -> String {
        self.core.toggle_hold(die);
        self.snapshot()
    }

    /// Scores the row with this id and returns the fresh snapshot.
    pub fn score(&mut self, id: &str) -> String {
        self.core.score(id);
        self.snapshot()
    }

    /// Abandons the game and starts over with a new seed.
    pub fn new_game(&mut self, seed: &str) -> String {
        self.core = Core::new(seed.parse().unwrap_or(0));
        self.snapshot()
    }

    /// The current decision point as JSON for the solver worker, or an
    /// empty string while there is nothing to advise on.
    #[must_use]
    pub fn solver_query(&self) -> String {
        self.core
            .query()
            .map(|query| serde_json::to_string(&query).expect("queries serialize"))
            .unwrap_or_default()
    }
}

/// The optimal-play table, built one tier per call inside a worker.
#[wasm_bindgen]
#[derive(Default)]
pub struct WebSolver {
    solver: Solver,
    tiers_done: u32,
}

#[wasm_bindgen]
impl WebSolver {
    /// Builds the dice tables; nothing is solved yet.
    #[wasm_bindgen(constructor)]
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Solves the next tier and returns overall progress in `0.0..=1.0`.
    ///
    /// Fourteen calls build the whole table (tiers 13 down to 0); extra
    /// calls are no-ops that keep returning 1.
    pub fn build_step(&mut self) -> f64 {
        if self.tiers_done < 14 {
            self.solver.solve_tier(13 - self.tiers_done);
            self.tiers_done += 1;
        }
        f64::from(self.tiers_done) / 14.0
    }

    /// EV-ranked actions for a [`WebGame::solver_query`] payload, best
    /// first, as JSON.
    pub fn advise(&mut self, query: &str) -> String {
        let rows = serde_json::from_str::<Query>(query)
            .map(|query| advice(&mut self.solver, &query))
            .unwrap_or_default();
        serde_json::to_string(&rows).expect("advice serializes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scripted full game: always score the first open row with a
    /// non-null potential; the pipeline must reach `game_over` with a
    /// full, consistent card in exactly 13 scores.
    #[test]
    fn a_full_game_reaches_game_over() {
        let mut core = Core::new(0x5EED);
        for _ in 0..13 {
            core.roll();
            let snapshot = core.snapshot();
            assert!(snapshot.rolled);
            let row = snapshot
                .scorecard
                .iter()
                .find(|row| row.potential.is_some())
                .expect("legal categories are non-empty until the card is full");
            core.score(row.id);
        }
        let snapshot = core.snapshot();
        assert!(snapshot.game_over);
        assert!(snapshot.scorecard.iter().all(|row| row.score.is_some()));
        assert_eq!(snapshot.log.len(), 26); // 13 rolls + 13 scores
    }

    /// Holds persist across rerolls and feed the engine as kept dice.
    #[test]
    fn holds_survive_a_reroll() {
        let mut core = Core::new(1);
        core.roll();
        let before = core.faces;
        core.toggle_hold(0);
        core.toggle_hold(3);
        core.roll();
        assert_eq!(core.faces[0], before[0]);
        assert_eq!(core.faces[3], before[3]);
        let snapshot = core.snapshot();
        assert_eq!(snapshot.rolls_left, 1);
        // Holds may not change after the third roll.
        core.roll();
        let held_before = core.held;
        core.toggle_hold(1);
        assert_eq!(core.held, held_before);
    }

    /// Advice rows are sorted, capped, and exactly one is recommended.
    #[test]
    fn advice_rows_are_ranked() {
        let mut solver = Solver::new();
        // Two open categories keep the lazy solve fast.
        let open = Category::Fives.bit().with(Category::Chance);
        let query = Query {
            state: State::new(!open, 30, false).index(),
            dice: "35556".to_owned(),
            rolls_left: 2,
        };
        let rows = advice(&mut solver, &query);
        assert!(!rows.is_empty() && rows.len() <= 6);
        assert!(rows.windows(2).all(|pair| pair[0].ev >= pair[1].ev));
        assert_eq!(rows.iter().filter(|row| row.recommended).count(), 1);
        assert!(rows[0].recommended);
    }

    /// A joker query straight from a loaded state: the forced upper box
    /// is the only category on offer, and the bonus rides on the EV.
    #[test]
    fn joker_advice_offers_only_the_forced_box() {
        let mut solver = Solver::new();
        let scored = !(Category::Fours.bit().with(Category::Chance));
        let query = Query {
            state: State::new(scored, 30, true).index(),
            dice: "44444".to_owned(),
            rolls_left: 0,
        };
        let rows = advice(&mut solver, &query);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].action, "score Fours");
        // 20 in the box, the 100-point bonus, and Chance still to play.
        assert!(rows[0].ev > 120.0);
    }
}
