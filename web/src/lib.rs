//! Browser front end for yahtzee-engine.
//!
//! The rules already live in the engine — [`Game`] validates every move —
//! so this crate only swaps the terminal I/O of `examples/play.rs` for a
//! JSON snapshot plus one method per click: roll, toggle a hold, score a
//! category.  Dice get positions and hold flags here (the engine speaks
//! multisets); everything else is a straight projection of engine state.
//!
//! Four modes share the machinery.  Seat 0 is the local human; in the two
//! bot modes seat 1 is the computer.  Solo and hotseat two-player run
//! entirely on the main thread, as does the Heuristic bot (it plays its
//! turn synchronously right after the human scores).  The Optimal bot needs
//! the solver table, which lives in the worker, so its turn is driven move
//! by move from JS: [`bot_roll`](WebGame::bot_roll), then the worker's
//! [`best_move`](WebSolver::best_move), then [`bot_apply`](WebGame::bot_apply).
//!
//! Two facades share the wasm module: [`WebGame`] runs the game on the main
//! thread, and [`WebSolver`] builds the optimal-play table inside a web
//! worker, one tier per [`build_step`](WebSolver::build_step).

use rand::rngs::StdRng;
use rand::{RngExt as _, SeedableRng};
use serde::{Deserialize, Serialize};
use wasm_bindgen::prelude::*;
use yahtzee_engine::{
    Category, Dice, Game, HeuristicBot, Keep, Phase, ScoreDelta, Solver, State, Strategy,
    TurnAction,
};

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
    /// applied; [`None`] while unrolled, filled, joker-forbidden, or when
    /// this is not the active human's card.
    potential: Option<u8>,
}

/// One player's card.
#[derive(Serialize)]
struct CardJson {
    /// Display name: `"You"`/`"Bot"`, `"Player 1"`/`"Player 2"`, or empty
    /// in solo.
    label: &'static str,
    scorecard: Vec<RowJson>,
    upper_total: u8,
    upper_bonus: u8,
    yahtzee_bonuses: u8,
    total: u16,
}

#[derive(Serialize)]
struct Snapshot {
    /// The 1-based turn number, `1..=13`.
    turn: u8,
    /// The seat to act, `0..players`.
    seat: usize,
    players: usize,
    /// Whether the human may act now (false while the Optimal bot plays).
    your_turn: bool,
    rolls_left: u8,
    /// Whether dice are showing (false at the very start of a turn).
    rolled: bool,
    dice: Vec<DieJson>,
    cards: Vec<CardJson>,
    game_over: bool,
    /// The lone leading seat once `game_over`; [`None`] mid-game or on a tie.
    winner: Option<usize>,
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

/// The Optimal bot's chosen move, worker to main thread and back into
/// [`WebGame::bot_apply`].
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum BotMove {
    Score { id: String },
    Reroll { keep: String },
}

/// Which kind of game is running.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// One human, with the advisor — the classic solo card.
    Solo,
    /// Two humans sharing the screen.
    Hotseat,
    /// Human (seat 0) versus the Heuristic bot (seat 1).
    Easy,
    /// Human (seat 0) versus the Optimal bot (seat 1).
    Hard,
}

impl Mode {
    fn parse(mode: &str) -> Self {
        match mode {
            "hotseat" => Self::Hotseat,
            "easy" => Self::Easy,
            "hard" => Self::Hard,
            _ => Self::Solo,
        }
    }

    fn players(self) -> usize {
        if self == Self::Solo { 1 } else { 2 }
    }

    /// The seat a bot occupies, if any.
    fn bot_seat(self) -> Option<usize> {
        matches!(self, Self::Easy | Self::Hard).then_some(1)
    }
}

// ---------------------------------------------------------------------------
// The game, native-testable
// ---------------------------------------------------------------------------

/// A game with positional dice, driven one click at a time.
struct Core {
    game: Game,
    rng: StdRng,
    /// Slot values from the last roll; meaningless until `rolled`.
    faces: [u8; 5],
    held: [bool; 5],
    log: Vec<String>,
    mode: Mode,
    /// Plays seat 1 in Easy mode; idle otherwise.
    bot: HeuristicBot,
}

impl Core {
    fn new(seed: u64, mode: Mode) -> Self {
        Self {
            game: Game::new(mode.players()),
            rng: StdRng::seed_from_u64(seed),
            faces: [1; 5],
            held: [false; 5],
            log: Vec::new(),
            mode,
            bot: HeuristicBot::new(),
        }
    }

    fn dice(&self) -> Dice {
        Dice::from_faces(self.faces).expect("slots always hold valid faces")
    }

    /// Whether dice are on the table for the current seat this turn — the
    /// engine's own flag, so it clears itself the instant a turn ends (human
    /// or bot) and can never linger as a stale preview into the next turn.
    fn rolled(&self) -> bool {
        self.game.dice().is_some()
    }

    fn kept(&self) -> Keep {
        let mut counts = [0u8; 6];
        for (i, &held) in self.held.iter().enumerate() {
            counts[usize::from(self.faces[i] - 1)] += u8::from(held);
        }
        Keep::from_counts(counts).expect("at most five held dice")
    }

    /// Whether a human is on the clock — always so outside the bot modes,
    /// and never once the game is over.
    fn human_to_act(&self) -> bool {
        !self.game.is_over() && self.mode.bot_seat() != Some(self.game.seat())
    }

    /// A seat's name for the card header and the log.
    fn seat_label(&self, seat: usize) -> &'static str {
        match self.mode {
            Mode::Solo => "",
            Mode::Hotseat => ["Player 1", "Player 2"][seat],
            Mode::Easy | Mode::Hard => ["You", "Bot"][seat],
        }
    }

    /// Appends a log line, tagged with the acting seat in multiplayer.
    fn log(&mut self, seat: usize, message: String) {
        let label = self.seat_label(seat);
        self.log.push(if label.is_empty() {
            message
        } else {
            format!("{label} · {message}")
        });
    }

    /// The scoring line for the log, bonuses noted.
    fn score_line(&self, category: Category, delta: &ScoreDelta) -> String {
        let mut line = format!("{}: {} points", category.name(), delta.value);
        if delta.yahtzee_bonus {
            line.push_str(" (+100 Yahtzee bonus)");
        }
        if delta.upper_bonus {
            line.push_str(" (+35 upper bonus)");
        }
        line
    }

    /// Rolls every unheld die.  A no-op unless the rules allow it and a
    /// human is to act.
    fn roll(&mut self) {
        if !self.human_to_act() {
            return;
        }
        match self.game.phase() {
            // Mid-turn the engine expects the hold declaration first.
            Phase::AwaitingAction if self.game.act(TurnAction::Reroll(self.kept())).is_err() => {
                return;
            }
            // The turn's first roll: no holds can carry over from whoever
            // held the tray last (a bot's turn reuses these slots).
            Phase::AwaitingRoll => self.held = [false; 5],
            _ => {}
        }
        for i in 0..5 {
            if !self.held[i] {
                self.faces[i] = self.rng.random_range(1..=6);
            }
        }
        self.game.roll(self.dice()).expect("a roll is due");
        let seat = self.game.seat();
        self.log(
            seat,
            format!("Turn {}: rolled {}", self.game.round() + 1, self.dice()),
        );
    }

    fn toggle_hold(&mut self, die: usize) {
        if die < 5 && self.rolled() && self.game.rolls_left() > 0 && self.human_to_act() {
            self.held[die] = !self.held[die];
        }
    }

    fn score(&mut self, id: &str) {
        if !self.human_to_act() {
            return;
        }
        let Some(category) = category_from_id(id) else {
            return;
        };
        if !self.rolled() {
            return;
        }
        let seat = self.game.seat();
        if let Ok(Some(delta)) = self.game.act(TurnAction::Score(category)) {
            let line = self.score_line(category, &delta);
            self.log(seat, line);
        }
    }

    /// The Heuristic (Easy) bot's move for the current roll, in the JSON
    /// [`bot_apply`](Core::bot_apply) consumes — the local counterpart to the
    /// worker's `best_move` for the Optimal bot, so JS animates both bots
    /// through the same `bot_roll` / `bot_apply` loop.  [`None`] unless the
    /// Easy bot is on the clock with dice showing.
    fn heuristic_move(&mut self) -> Option<BotMove> {
        if self.mode != Mode::Easy || !self.is_bot_turn() || self.game.dice().is_none() {
            return None;
        }
        let action = {
            let view = self.game.view();
            if view.rolls_left() > 0 {
                self.bot.choose_action(&view)
            } else {
                TurnAction::Score(self.bot.choose_category(&view))
            }
        };
        Some(match action {
            TurnAction::Reroll(keep) => BotMove::Reroll { keep: keep.to_string() },
            TurnAction::Score(category) => BotMove::Score {
                id: category_id(category).to_owned(),
            },
        })
    }

    /// Whether a bot is on the clock and awaits main-thread orchestration
    /// (`bot_roll` / `bot_apply`).  Both bots animate their turn move by move
    /// from JS: the Optimal bot asks the worker, the Easy bot `heuristic_move`.
    fn is_bot_turn(&self) -> bool {
        !self.game.is_over() && self.mode.bot_seat() == Some(self.game.seat())
    }

    /// Mirrors the engine's dice into the positional tray, marking the dice
    /// kept from last roll — so the Optimal bot's roll shows on screen.
    fn sync_tray(&mut self) {
        let dice = self.game.dice().expect("dice are showing");
        let mut kept = self.game.kept().counts();
        for (slot, face) in dice.faces().enumerate() {
            self.faces[slot] = face;
            let i = usize::from(face - 1);
            self.held[slot] = kept[i] > 0;
            kept[i] = kept[i].saturating_sub(1);
        }
    }

    /// Rolls the Optimal bot's dice.  A no-op unless it is the bot's turn
    /// with a roll due.
    fn bot_roll(&mut self) {
        if !self.is_bot_turn() || self.game.phase() != Phase::AwaitingRoll {
            return;
        }
        let seat = self.game.seat();
        let first = self.game.kept().is_empty();
        let dice = self.game.roll_with(&mut self.rng).expect("a roll is due");
        self.sync_tray();
        let message = if first {
            format!("Turn {}: rolled {dice}", self.game.round() + 1)
        } else {
            format!("rolled {dice}")
        };
        self.log(seat, message);
    }

    /// The Optimal bot's current decision point for the worker.
    fn bot_query(&self) -> Option<Query> {
        let dice = self.game.dice()?;
        self.is_bot_turn().then(|| Query {
            state: self.game.scorecard(self.game.seat()).state().index(),
            dice: dice.to_string(),
            rolls_left: self.game.rolls_left(),
        })
    }

    /// Applies the bot's chosen move through the engine.  A reroll leaves
    /// the bot on the clock (roll again); a score ends its turn.
    fn bot_apply(&mut self, mv: &BotMove) {
        if !self.is_bot_turn() {
            return;
        }
        let seat = self.game.seat();
        match mv {
            BotMove::Reroll { keep } => {
                let Ok(keep) = keep.parse::<Keep>() else {
                    return;
                };
                if self.game.act(TurnAction::Reroll(keep)).is_ok() {
                    let message = if keep.is_empty() {
                        "rerolls all".to_owned()
                    } else {
                        format!("keeps [{keep}]")
                    };
                    self.log(seat, message);
                }
            }
            BotMove::Score { id } => {
                let Some(category) = category_from_id(id) else {
                    return;
                };
                if let Ok(Some(delta)) = self.game.act(TurnAction::Score(category)) {
                    let line = self.score_line(category, &delta);
                    self.log(seat, line);
                }
            }
        }
    }

    /// The lone leading seat, or [`None`] on a tie.  Read at game over.
    fn winner(&self) -> Option<usize> {
        let totals = self.game.totals();
        let best = *totals.iter().max()?;
        let mut leaders = totals.iter().enumerate().filter(|&(_, &total)| total == best);
        let leader = leaders.next().map(|(seat, _)| seat);
        // A unique maximum is a winner; a shared one is a tie.
        leaders.next().map_or(leader, |_| None)
    }

    fn snapshot(&self) -> Snapshot {
        let game_over = self.game.is_over();
        let seat = self.game.seat();
        // The dice preview — and thus a clickable card — belongs only to
        // the human whose turn it is, never an idle opponent or a bot.
        let preview = (self.rolled() && self.human_to_act()).then(|| self.dice());
        let cards = (0..self.game.scorecards().len())
            .map(|s| {
                let card = self.game.scorecard(s);
                let state = card.state();
                let dice = if s == seat { preview } else { None };
                CardJson {
                    label: self.seat_label(s),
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
                }
            })
            .collect();
        Snapshot {
            turn: self.game.round().min(12) + 1,
            seat,
            players: self.game.scorecards().len(),
            your_turn: self.human_to_act(),
            rolls_left: self.game.rolls_left(),
            rolled: self.rolled(),
            dice: (0..5)
                .map(|i| DieJson {
                    value: self.faces[i],
                    held: self.held[i],
                })
                .collect(),
            cards,
            game_over,
            winner: game_over.then(|| self.winner()).flatten(),
            log: self.log.clone(),
        }
    }

    /// The active human's decision point for the solver worker, or [`None`]
    /// while there is nothing to advise on (including a bot's turn).
    fn query(&self) -> Option<Query> {
        (self.rolled() && self.human_to_act()).then(|| Query {
            state: self.game.scorecard(self.game.seat()).state().index(),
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

/// The solver's optimal move for one decision point, for the Optimal bot.
fn best_move(solver: &mut Solver, query: &Query) -> Option<BotMove> {
    let state = State::from_index(query.state)?;
    let dice = query.dice.parse::<Dice>().ok()?;
    Some(match solver.best_action(state, dice, query.rolls_left) {
        TurnAction::Score(category) => BotMove::Score {
            id: category_id(category).to_owned(),
        },
        TurnAction::Reroll(keep) => BotMove::Reroll {
            keep: keep.to_string(),
        },
    })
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
    /// precision, so the seed travels as text) and a mode: `solo`,
    /// `hotseat`, `easy`, or `hard`.
    #[wasm_bindgen(constructor)]
    #[must_use]
    pub fn new(seed: &str, mode: &str) -> Self {
        Self {
            core: Core::new(seed.parse().unwrap_or(0), Mode::parse(mode)),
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

    /// Scores the row with this id and returns the fresh snapshot.  In Easy
    /// mode the bot's reply turn is played out before returning.
    pub fn score(&mut self, id: &str) -> String {
        self.core.score(id);
        self.snapshot()
    }

    /// Abandons the game and starts over with a new seed and mode.
    pub fn new_game(&mut self, seed: &str, mode: &str) -> String {
        self.core = Core::new(seed.parse().unwrap_or(0), Mode::parse(mode));
        self.snapshot()
    }

    /// The active human's decision point as JSON for the solver worker, or
    /// an empty string while there is nothing to advise on.
    #[must_use]
    pub fn solver_query(&self) -> String {
        self.core
            .query()
            .map(|query| serde_json::to_string(&query).expect("queries serialize"))
            .unwrap_or_default()
    }

    /// Whether the Optimal bot is to move (Hard mode); the UI then drives
    /// [`bot_roll`](Self::bot_roll)/[`bot_apply`](Self::bot_apply).
    #[must_use]
    pub fn is_bot_turn(&self) -> bool {
        self.core.is_bot_turn()
    }

    /// Rolls the Optimal bot's dice and returns the fresh snapshot.
    pub fn bot_roll(&mut self) -> String {
        self.core.bot_roll();
        self.snapshot()
    }

    /// The Optimal bot's decision point as JSON for the worker, or empty if
    /// none is due.
    #[must_use]
    pub fn bot_query(&self) -> String {
        self.core
            .bot_query()
            .map(|query| serde_json::to_string(&query).expect("queries serialize"))
            .unwrap_or_default()
    }

    /// Applies the worker's [`WebSolver::best_move`] reply and returns the
    /// fresh snapshot.
    pub fn bot_apply(&mut self, move_json: &str) -> String {
        if let Ok(mv) = serde_json::from_str::<BotMove>(move_json) {
            self.core.bot_apply(&mv);
        }
        self.snapshot()
    }

    /// The Easy bot's next move as the JSON [`bot_apply`](Self::bot_apply)
    /// consumes, or empty if it is not on the clock.  Lets JS drive the
    /// Heuristic bot move by move — no worker, no solver table.
    pub fn heuristic_move(&mut self) -> String {
        self.core
            .heuristic_move()
            .map(|mv| serde_json::to_string(&mv).expect("a move serializes"))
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

    /// A ready solver from a precomputed value table (the `examples/dump`
    /// blob: a raw little-endian `f64` array of `1 << 20` entries), so the
    /// worker loads instead of solving.  [`None`] on a wrong-sized blob, so
    /// the caller can fall back to [`build_step`](Self::build_step).
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Option<WebSolver> {
        let values: Vec<f64> = bytes
            .chunks_exact(8)
            .map(|b| f64::from_le_bytes(b.try_into().expect("chunks_exact(8)")))
            .collect();
        (values.len() == 1 << 20).then(|| WebSolver {
            solver: Solver::from_table(values),
            tiers_done: 14,
        })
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

    /// The Optimal bot's move for a [`WebGame::bot_query`] payload, as the
    /// JSON [`WebGame::bot_apply`] consumes, or empty on a bad query.
    pub fn best_move(&mut self, query: &str) -> String {
        serde_json::from_str::<Query>(query)
            .ok()
            .and_then(|query| best_move(&mut self.solver, &query))
            .map(|mv| serde_json::to_string(&mv).expect("a move serializes"))
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scripted full solo game: always score the first open row with a
    /// non-null potential; the pipeline must reach `game_over` with a full,
    /// consistent card in exactly 13 scores.
    #[test]
    fn a_full_game_reaches_game_over() {
        let mut core = Core::new(0x5EED, Mode::Solo);
        for _ in 0..13 {
            core.roll();
            let snapshot = core.snapshot();
            assert!(snapshot.rolled);
            let card = &snapshot.cards[0];
            let row = card
                .scorecard
                .iter()
                .find(|row| row.potential.is_some())
                .expect("legal categories are non-empty until the card is full");
            core.score(row.id);
        }
        let snapshot = core.snapshot();
        assert!(snapshot.game_over);
        assert_eq!(snapshot.cards.len(), 1);
        assert!(snapshot.cards[0].scorecard.iter().all(|row| row.score.is_some()));
        assert_eq!(snapshot.log.len(), 26); // 13 rolls + 13 scores
    }

    /// Two humans alternate seats to a full board, and a winner (or tie) is
    /// declared from the totals.
    #[test]
    fn two_players_alternate_to_a_winner() {
        let mut core = Core::new(0x5EED, Mode::Hotseat);
        let mut seats = Vec::new();
        while !core.snapshot().game_over {
            core.roll();
            let snapshot = core.snapshot();
            seats.push(snapshot.seat);
            let card = &snapshot.cards[snapshot.seat];
            let row = card
                .scorecard
                .iter()
                .find(|row| row.potential.is_some())
                .expect("an open box until the card is full");
            core.score(row.id);
        }
        let snapshot = core.snapshot();
        assert!(snapshot.game_over);
        assert_eq!(snapshot.cards.len(), 2);
        assert!(snapshot
            .cards
            .iter()
            .all(|card| card.scorecard.iter().all(|row| row.score.is_some())));
        // 13 turns each, strictly alternating 0, 1, 0, 1, …
        assert_eq!(seats.len(), 26);
        assert!(seats.chunks(2).all(|pair| pair == [0, 1]));
        let totals = [snapshot.cards[0].total, snapshot.cards[1].total];
        if totals[0] == totals[1] {
            assert_eq!(snapshot.winner, None);
        } else {
            assert_eq!(snapshot.winner, Some(usize::from(totals[1] > totals[0])));
        }
    }

    /// The Heuristic bot fills its own card when the human hands it the
    /// turn; a full Easy game ends with both cards complete.
    #[test]
    fn easy_bot_plays_its_own_turns() {
        let mut core = Core::new(0x1234, Mode::Easy);
        while !core.snapshot().game_over {
            core.roll();
            let snapshot = core.snapshot();
            // The human only ever acts on seat 0.
            assert_eq!(snapshot.seat, 0);
            assert!(snapshot.your_turn);
            let row = snapshot.cards[0]
                .scorecard
                .iter()
                .find(|row| row.potential.is_some())
                .expect("an open box until the card is full");
            core.score(row.id);
            // The Easy bot's turn is now driven from JS move by move, exactly
            // like the Optimal bot; mirror that loop here.
            while core.is_bot_turn() {
                core.bot_roll();
                assert!(core.snapshot().rolled, "the bot's dice show while it plays");
                let mv = core
                    .heuristic_move()
                    .expect("a move while the Easy bot is on the clock");
                core.bot_apply(&mv);
            }
            // The bot's dice never linger into the human's next turn.
            assert!(!core.snapshot().rolled);
        }
        let snapshot = core.snapshot();
        assert!(snapshot
            .cards
            .iter()
            .all(|card| card.scorecard.iter().all(|row| row.score.is_some())));
    }

    /// After the Optimal bot scores, its dice must not linger as the human's
    /// clickable preview: the tray is cleared and no card shows potentials.
    #[test]
    fn hard_bot_score_clears_the_tray() {
        let mut core = Core::new(0x5EED, Mode::Hard);
        // Human plays seat 0's turn to hand the clock to the bot.
        core.roll();
        let row = core.snapshot().cards[0]
            .scorecard
            .iter()
            .find(|row| row.potential.is_some())
            .expect("an open box")
            .id;
        core.score(row);
        assert!(core.is_bot_turn());
        // Bot rolls, then scores Chance (always legal on a fresh card).
        core.bot_roll();
        assert!(core.snapshot().rolled);
        core.bot_apply(&BotMove::Score { id: "chance".to_owned() });
        let snapshot = core.snapshot();
        assert!(!snapshot.rolled, "the bot's dice must be cleared");
        assert!(snapshot.your_turn);
        assert!(snapshot.cards.iter().all(|card| {
            card.scorecard.iter().all(|row| row.potential.is_none())
        }));
    }

    /// With no rolls left and one box open, the Optimal bot must score it.
    #[test]
    fn best_move_takes_the_open_box() {
        let mut solver = Solver::new();
        let state = State::new(!Category::Chance.bit(), 0, false);
        let query = Query {
            state: state.index(),
            dice: "12345".to_owned(),
            rolls_left: 0,
        };
        match best_move(&mut solver, &query).expect("a move") {
            BotMove::Score { id } => assert_eq!(id, "chance"),
            BotMove::Reroll { .. } => panic!("must score with no rolls left"),
        }
    }

    /// Holds persist across rerolls and feed the engine as kept dice.
    #[test]
    fn holds_survive_a_reroll() {
        let mut core = Core::new(1, Mode::Solo);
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

    /// A joker query straight from a loaded state: the forced upper box is
    /// the only category on offer, and the bonus rides on the EV.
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
