// Copyright: Ankitects Pty Ltd and contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! Replays the review log into the RWKV-Instant model and keeps the warmed
//! model in memory, so recall predictions can be made while studying.
//!
//! Replay follows the JSchoreels/anki fork's canonical history rules:
//! - only real answers (ease 1-4) of learning, review, relearning, filtered,
//!   manual (Grade Now) and rescheduled kinds; filtered previews (factor 0) are
//!   skipped
//! - a card's history restarts after Forget (a manual entry with ease 0 and
//!   factor 0), and at its latest learning start (a learning answer not
//!   preceded by another learning answer)
//! - cards that are currently new are skipped.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fmt;

use crate::card::CardQueue;
use crate::card::CardType;
use crate::prelude::*;
use crate::rwkv::instant::AnswerCheckpoint;
use crate::rwkv::instant::InstantModel;
use crate::rwkv::ReviewInput;
use crate::scheduler::timing::SchedTimingToday;

/// Answers fed to the model per call during a full replay.
const REPLAY_CHUNK: usize = 16_384;

/// How many of the latest review-log entries can be taken back without a
/// full replay: as many steps as Anki's undo keeps.
const UNDO_CHECKPOINTS: usize = crate::undo::UNDO_LIMIT;

/// Matches Forget's revlog entry.
const RESET_CONDITION: &str = "type = 4 and ease = 0 and factor = 0";

/// Revlog entries that count as answers for the RWKV history.
const ANSWER_CONDITION: &str = "r.ease between 1 and 4 and r.type in (0, 1, 2, 3, 4, 5) \
     and not (r.type = 3 and r.factor = 0)";

/// The dataset's review states (the fork's `RwkvReviewState`): 0 marks a
/// learning start; other answers are the revlog kind + 1.
const LEARN_START_STATE: i64 = 0;

/// Where the review log stands, as [Collection::revlog_extent] reads it.
struct RevlogExtent {
    /// The highest revlog id, or 0 for an empty log.
    last_id: i64,
    /// How many entries the log holds.
    count: i64,
    /// How many of them are at or below the point already replayed.
    kept: i64,
}

#[derive(Debug, Clone)]
struct HistoryRow {
    review_id: i64,
    card_id: i64,
    note_id: i64,
    deck_id: i64,
    preset_id: Option<i64>,
    ease: u8,
    duration_millis: i64,
    review_kind: i64,
}

#[derive(Debug, Clone, Copy)]
struct CardHistory {
    last_review_id: i64,
    last_kind: i64,
}

/// The history as it was before one review-log entry was picked up, so that
/// when the entry is removed again (an undo) it can be put back instead of
/// replaying the whole log. Kept in memory only, for the latest
/// [UNDO_CHECKPOINTS] entries: older ones can no longer be undone.
struct EntryCheckpoint {
    /// The entry this was taken before.
    review_id: i64,
    /// Where the replay stood in the log before the entry.
    last_revlog_id: i64,
    revlog_count: i64,
    /// None for entries the model does not replay (Set Due Date, filtered
    /// previews and the like), which only move the position.
    answer: Option<ReplayedAnswer>,
}

/// An answer the model replayed, and what it changed.
struct ReplayedAnswer {
    card_id: i64,
    /// The card's history before the answer; None if it had none.
    card: Option<CardHistory>,
    model: AnswerCheckpoint,
}

/// The day a review belongs to, relative to the scheduler's current day.
fn historical_day_offset(review_id: i64, timing: &SchedTimingToday) -> i64 {
    let review_secs = review_id / 1000;
    let days_before_today = (timing.next_day_at.0 - 1 - review_secs).max(0) / 86_400;
    (timing.days_elapsed as i64 - days_before_today).max(0)
}

/// Start of the collection's first day. Replayed answers are placed on days
/// relative to it, so they keep their day when the scheduler day rolls over.
fn day_zero(timing: &SchedTimingToday) -> i64 {
    timing.next_day_at.0 - (timing.days_elapsed as i64 + 1) * 86_400
}

/// Whether a replay built with `saved` day zero can be extended. Changing
/// the rollover hour or time zone moves day zero; a daylight saving change
/// moves it by an hour, which is tolerated.
fn same_day_zero(saved: i64, current: i64) -> bool {
    (saved - current).abs() <= 2 * 3600
}

pub(crate) struct InstantHistory {
    model: InstantModel,
    day_zero: i64,
    last_revlog_id: i64,
    revlog_count: i64,
    cards: HashMap<i64, CardHistory>,
    /// The review log no longer extends what was replayed, and the change
    /// could not be taken back with [Self::checkpoints] (a Forget, a
    /// relearned new card, a sync of older entries, or an undo of an entry
    /// picked up before the model was rebuilt or loaded). Predictions still
    /// use this state until a rebuild replaces it in the background.
    pub(super) stale: bool,
    /// Loaded from the saved state rather than replayed.
    restored: bool,
    /// The latest entries picked up, oldest first, so an undo can take them
    /// back. Cleared when the history goes stale.
    checkpoints: VecDeque<EntryCheckpoint>,
}

impl fmt::Debug for InstantHistory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InstantHistory")
            .field("day_zero", &self.day_zero)
            .field("stale", &self.stale)
            .field("restored", &self.restored)
            .field("last_revlog_id", &self.last_revlog_id)
            .field("revlog_count", &self.revlog_count)
            .field("cards", &self.cards.len())
            .field("checkpoints", &self.checkpoints.len())
            .finish()
    }
}

/// What a card looks like to the model right now.
pub(crate) struct QueryCard<'a> {
    pub card: &'a Card,
    pub preset_id: Option<i64>,
}

impl InstantHistory {
    fn new(timing: &SchedTimingToday) -> Result<Self> {
        Ok(Self {
            model: InstantModel::load().or_invalid("RWKV model")?,
            day_zero: day_zero(timing),
            last_revlog_id: 0,
            revlog_count: 0,
            cards: HashMap::new(),
            stale: false,
            restored: false,
            checkpoints: VecDeque::new(),
        })
    }

    /// Predicted probability of recall for each card if shown now.
    pub(crate) fn predict(
        &mut self,
        cards: &[QueryCard<'_>],
        timing: &SchedTimingToday,
    ) -> Result<Vec<f32>> {
        let queries = cards
            .iter()
            .map(|query| self.query_input(query, timing))
            .collect();
        self.model.predict(queries).or_invalid("RWKV prediction")
    }

    fn query_input(&self, query: &QueryCard<'_>, timing: &SchedTimingToday) -> ReviewInput {
        let card = query.card;
        // Prefer the replayed history, so the query lines up with the state.
        let last_review_secs = self
            .cards
            .get(&card.id.0)
            .map(|history| history.last_review_id / 1000)
            .or(card.last_review_time.map(|time| time.0));
        let elapsed_seconds = last_review_secs.map(|secs| timing.now.0.saturating_sub(secs).max(0));
        let is_learning = card.ctype == CardType::Learn
            && matches!(card.queue, CardQueue::Learn | CardQueue::DayLearn);
        let elapsed_days = if is_learning {
            None
        } else {
            last_review_secs
                .map(|secs| timing.next_day_at.elapsed_days_since(TimestampSecs(secs)) as i64)
        };
        let card_type = match (card.ctype, card.queue) {
            (CardType::Learn, _) => 1,
            (CardType::Relearn, _) => 3,
            _ => 2,
        };
        ReviewInput {
            card_id: card.id.0,
            note_id: Some(card.note_id.0),
            deck_id: Some(card.original_or_current_deck_id().0),
            preset_id: query.preset_id,
            is_query: true,
            ease: None,
            duration_millis: None,
            card_type: Some(card_type),
            day_offset: Some(timing.days_elapsed as i64),
            current_elapsed_days: elapsed_days,
            current_elapsed_seconds: elapsed_seconds,
            target_retentions: [None; 4],
            enforce_grade_order: true,
        }
    }

    fn answer_input(
        &mut self,
        row: &HistoryRow,
        learning_start: bool,
        timing: &SchedTimingToday,
    ) -> ReviewInput {
        let day_offset = historical_day_offset(row.review_id, timing);
        let previous = self.cards.insert(
            row.card_id,
            CardHistory {
                last_review_id: row.review_id,
                last_kind: row.review_kind,
            },
        );
        let (elapsed_days, elapsed_seconds) = match previous {
            Some(previous) => (
                (day_offset - historical_day_offset(previous.last_review_id, timing)).max(0),
                ((row.review_id - previous.last_review_id) / 1000).max(0),
            ),
            None => (-1, -1),
        };
        ReviewInput {
            card_id: row.card_id,
            note_id: Some(row.note_id),
            deck_id: Some(row.deck_id),
            preset_id: row.preset_id,
            is_query: false,
            ease: Some(row.ease),
            duration_millis: Some(row.duration_millis),
            card_type: Some(if learning_start {
                LEARN_START_STATE
            } else {
                row.review_kind + 1
            }),
            day_offset: Some(day_offset),
            current_elapsed_days: Some(elapsed_days),
            current_elapsed_seconds: Some(elapsed_seconds),
            target_retentions: [None; 4],
            enforce_grade_order: true,
        }
    }

    /// The input for the next answer picked up from the log, which starts a
    /// card's history if it is a learning answer of a card with none yet.
    fn next_answer_input(&mut self, row: &HistoryRow, timing: &SchedTimingToday) -> ReviewInput {
        let learning_start = row.review_kind == 0 && !self.cards.contains_key(&row.card_id);
        self.answer_input(row, learning_start, timing)
    }

    fn replay(&mut self, inputs: Vec<ReviewInput>) -> Result<()> {
        self.model.replay(inputs).or_invalid("RWKV replay")
    }

    fn push_checkpoint(&mut self, checkpoint: EntryCheckpoint) {
        self.checkpoints.push_back(checkpoint);
        if self.checkpoints.len() > UNDO_CHECKPOINTS {
            self.checkpoints.pop_front();
        }
    }

    /// Puts the history back to before the entry `checkpoint` was taken for.
    /// Only the newest checkpoint may be restored.
    fn restore_checkpoint(&mut self, checkpoint: EntryCheckpoint) -> Result<()> {
        if let Some(answer) = checkpoint.answer {
            self.model.restore(answer.model).or_invalid("RWKV undo")?;
            match answer.card {
                Some(card) => self.cards.insert(answer.card_id, card),
                None => self.cards.remove(&answer.card_id),
            };
        }
        self.last_revlog_id = checkpoint.last_revlog_id;
        self.revlog_count = checkpoint.revlog_count;
        Ok(())
    }

    /// Whether the log still holds every entry replayed, unchanged.
    fn extended_by(&self, extent: &RevlogExtent) -> bool {
        extent.kept == self.revlog_count && extent.last_id >= self.last_revlog_id
    }

    fn mark_stale(&mut self) {
        self.stale = true;
        self.checkpoints.clear();
    }
}

impl Collection {
    /// The RWKV-Instant model, with every answer in the review log replayed.
    /// The model is restored from disk or replayed in full the first time;
    /// after that, new answers are added, and the latest ones taken back
    /// again if they are removed from the log (an undo). If the review log
    /// changed in a way that needs a full replay, the current model is
    /// returned marked stale, and new answers keep being added to it until a
    /// replay replaces it: see [Collection::rebuild_stale_instant_history].
    pub(crate) fn instant_history(&mut self) -> Result<&mut InstantHistory> {
        let timing = self.timing_today()?;
        let zero = day_zero(&timing);
        let mut history = self.state.instant_history.take();
        if history.is_none() {
            history = self.load_instant_history();
        }
        let mut history = match history {
            Some(history) if same_day_zero(history.day_zero, zero) => history,
            _ => self.build_instant_history(&timing)?,
        };
        let mut extent = self.revlog_extent(history.last_revlog_id)?;
        if !history.extended_by(&extent) && self.rewind_instant_history(&mut history)? {
            extent = self.revlog_extent(history.last_revlog_id)?;
        }
        if (history.last_revlog_id != extent.last_id || history.revlog_count != extent.count)
            && !self.append_instant_history(&mut history, &timing, &extent)?
        {
            // The log no longer extends what was replayed, so a full replay
            // is needed to be exact. Until one happens, carry on from the
            // log as it stands: that keeps the answers given since in the
            // model, rather than freezing it for the session (a client with
            // no background prefetch never rebuilds).
            history.mark_stale();
            history.last_revlog_id = extent.last_id;
            history.revlog_count = extent.count;
        }
        Ok(self.state.instant_history.insert(history))
    }

    /// Takes back the latest entries picked up that are no longer in the log
    /// (an undo), newest first, from [InstantHistory::checkpoints]. Returns
    /// true if any were. Whether that was enough is left to the caller: an
    /// entry removed from further back still needs a full replay.
    fn rewind_instant_history(&mut self, history: &mut InstantHistory) -> Result<bool> {
        let Some(oldest) = history.checkpoints.front() else {
            return Ok(false);
        };
        let present: HashSet<i64> = self
            .storage
            .db
            .prepare_cached("select id from revlog where id >= ?")?
            .query_map([oldest.review_id], |row| row.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        let mut rewound = false;
        while history
            .checkpoints
            .back()
            .is_some_and(|checkpoint| !present.contains(&checkpoint.review_id))
        {
            let checkpoint = history.checkpoints.pop_back().unwrap();
            if let Err(err) = history.restore_checkpoint(checkpoint) {
                // the model may be partly restored: leave it to a rebuild
                tracing::warn!("RWKV-Instant undo failed: {err}");
                history.mark_stale();
                return Ok(true);
            }
            rewound = true;
        }
        Ok(rewound)
    }

    /// Replays the whole review log if the model is stale. Slow on large
    /// collections, so only called from background operations. Returns true
    /// if it rebuilt.
    pub(crate) fn rebuild_stale_instant_history(&mut self) -> Result<bool> {
        if !self.instant_history()?.stale {
            return Ok(false);
        }
        let timing = self.timing_today()?;
        self.state.instant_history = Some(self.build_instant_history(&timing)?);
        Ok(true)
    }

    /// The highest revlog id, the number of entries, and the number of them
    /// at or below `replayed_to`. All three come from one pass over the log,
    /// as this is checked after every answer.
    fn revlog_extent(&self, replayed_to: i64) -> Result<RevlogExtent> {
        Ok(self.storage.db.query_row(
            "select coalesce(max(id), 0), count(), coalesce(sum(id <= ?), 0) from revlog",
            [replayed_to],
            |row| {
                Ok(RevlogExtent {
                    last_id: row.get(0)?,
                    count: row.get(1)?,
                    kept: row.get(2)?,
                })
            },
        )?)
    }

    /// Replay entries added since the last sync. Returns false if a full
    /// rebuild is needed instead, leaving the history as it was.
    fn append_instant_history(
        &mut self,
        history: &mut InstantHistory,
        timing: &SchedTimingToday,
        extent: &RevlogExtent,
    ) -> Result<bool> {
        // The replayed entries must all still be there, with nothing older
        // added (an undo, Check Database or a sync can change them).
        if !history.extended_by(extent) {
            return Ok(false);
        }
        let resets: i64 = self.storage.db.query_row(
            &format!("select count() from revlog where id > ? and {RESET_CONDITION}"),
            [history.last_revlog_id],
            |row| row.get(0),
        )?;
        if resets > 0 {
            return Ok(false);
        }
        let rows = self.instant_history_rows(Some(history.last_revlog_id))?;
        let mut last_kinds = HashMap::new();
        for row in &rows {
            let previous_kind = last_kinds
                .get(&row.card_id)
                .or_else(|| history.cards.get(&row.card_id).map(|card| &card.last_kind));
            if row.review_kind == 0 && previous_kind.is_some_and(|kind| *kind != 0) {
                // a new learning start discards the card's earlier history
                return Ok(false);
            }
            last_kinds.insert(row.card_id, row.review_kind);
        }
        // Every new entry, answers or not, so each of the latest can be
        // taken back.
        let entry_ids: Vec<i64> = self
            .storage
            .db
            .prepare_cached("select id from revlog where id > ? order by id")?
            .query_map([history.last_revlog_id], |row| row.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        let known: HashSet<i64> = entry_ids.iter().copied().collect();
        if history.revlog_count + entry_ids.len() as i64 != extent.count
            || rows.iter().any(|row| !known.contains(&row.review_id))
        {
            // changed in between; should not happen
            return Ok(false);
        }

        // Entries too old to be undone are replayed together; the latest
        // one at a time, each after a checkpoint of what it changes.
        let first_undoable = entry_ids.len().saturating_sub(UNDO_CHECKPOINTS);
        let split = entry_ids.get(first_undoable).map_or(rows.len(), |id| {
            rows.partition_point(|row| row.review_id < *id)
        });
        let (older, latest) = rows.split_at(split);
        let inputs = older
            .iter()
            .map(|row| history.next_answer_input(row, timing))
            .collect();
        history.replay(inputs)?;
        if first_undoable > 0 {
            // the older entries are no longer the latest
            history.checkpoints.clear();
            history.last_revlog_id = entry_ids[first_undoable - 1];
            history.revlog_count += first_undoable as i64;
        }
        let mut latest = latest.iter().peekable();
        for &entry_id in &entry_ids[first_undoable..] {
            let answer = match latest.next_if(|row| row.review_id == entry_id) {
                Some(row) => {
                    let card = history.cards.get(&row.card_id).copied();
                    let input = history.next_answer_input(row, timing);
                    let model = history.model.checkpoint(&input);
                    history.replay(vec![input])?;
                    Some(ReplayedAnswer {
                        card_id: row.card_id,
                        card,
                        model,
                    })
                }
                None => None,
            };
            let checkpoint = EntryCheckpoint {
                review_id: entry_id,
                last_revlog_id: history.last_revlog_id,
                revlog_count: history.revlog_count,
                answer,
            };
            history.push_checkpoint(checkpoint);
            history.last_revlog_id = entry_id;
            history.revlog_count += 1;
        }
        debug_assert_eq!(history.last_revlog_id, extent.last_id);
        debug_assert_eq!(history.revlog_count, extent.count);
        Ok(true)
    }

    fn build_instant_history(&mut self, timing: &SchedTimingToday) -> Result<InstantHistory> {
        let started = std::time::Instant::now();
        let mut history = InstantHistory::new(timing)?;
        let extent = self.revlog_extent(0)?;
        let rows = self.instant_history_rows(None)?;
        let starts = replay_starts(&rows);
        let mut inputs = Vec::with_capacity(REPLAY_CHUNK);
        let mut replayed = 0;
        for row in &rows {
            let (start_id, learning_start_id) = starts[&row.card_id];
            if row.review_id < start_id {
                continue;
            }
            let input = history.answer_input(row, Some(row.review_id) == learning_start_id, timing);
            inputs.push(input);
            replayed += 1;
            if inputs.len() == REPLAY_CHUNK {
                history.replay(std::mem::take(&mut inputs))?;
            }
        }
        history.replay(inputs)?;
        history.last_revlog_id = extent.last_id;
        history.revlog_count = extent.count;
        tracing::debug!(
            reviews = replayed,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "built RWKV-Instant history"
        );
        Ok(history)
    }

    /// Answers in review order, after each card's latest Forget. With
    /// `after`, only entries newer than that revlog id.
    ///
    /// The Forgets are only looked up for a full replay. Picking up newer
    /// entries does not need them: a Forget of its own after that point
    /// sends [Collection::append_instant_history] off to a full replay
    /// instead, and an earlier one is older than every entry fetched here.
    /// Looking them up anyway would read the whole log after every answer.
    fn instant_history_rows(&mut self, after: Option<i64>) -> Result<Vec<HistoryRow>> {
        let presets: HashMap<i64, i64> = self
            .storage
            .get_all_decks()?
            .into_iter()
            .filter_map(|deck| deck.config_id().map(|config| (deck.id.0, config.0)))
            .collect();
        let columns = "select r.id, r.cid, c.nid,
  case when c.odid != 0 then c.odid else c.did end, r.ease, r.time, r.type";
        let sql = if after.is_some() {
            format!(
                "{columns}
from revlog r
join cards c on c.id = r.cid
where {ANSWER_CONDITION}
  and c.type != 0
  and r.id > ?
order by r.id"
            )
        } else {
            format!(
                "with latest_resets as (
  select cid, max(id) as reset_id from revlog where {RESET_CONDITION} group by cid
)
{columns}
from revlog r
join cards c on c.id = r.cid
left join latest_resets resets on resets.cid = r.cid
where {ANSWER_CONDITION}
  and c.type != 0
  and r.id > coalesce(resets.reset_id, 0)
  and r.id > ?
order by r.id"
            )
        };
        let mut stmt = self.storage.db.prepare(&sql)?;
        let rows = stmt
            .query_map([after.unwrap_or(0)], |row| {
                let deck_id: i64 = row.get(3)?;
                Ok(HistoryRow {
                    review_id: row.get(0)?,
                    card_id: row.get(1)?,
                    note_id: row.get(2)?,
                    deck_id,
                    preset_id: presets.get(&deck_id).copied(),
                    ease: row.get(4)?,
                    duration_millis: row.get(5)?,
                    review_kind: row.get(6)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}

/// Saved model state, next to the collection. Rebuilt from the review log
/// if missing or out of date, so it is never synced or backed up.
const CACHE_EXTENSION: &str = "rwkv";
const CACHE_MAGIC: &[u8; 16] = b"ANKIRWKVINSTANT\0";
const CACHE_VERSION: u64 = 1;

impl Collection {
    fn instant_history_cache_path(&self) -> Option<std::path::PathBuf> {
        // in-memory collections (tests) have no folder to save into
        (self.col_path.extension().is_some() && self.col_path.parent().is_some())
            .then(|| self.col_path.with_extension(CACHE_EXTENSION))
    }

    /// Saves the model, when it is up to date, so the next start does not
    /// replay the whole review log. Called when the collection is closed.
    pub(crate) fn save_instant_history(&mut self) -> Result<()> {
        let Some(path) = self.instant_history_cache_path() else {
            return Ok(());
        };
        if self.state.instant_history.is_none() {
            return Ok(());
        }
        // add answers given since the last card was fetched
        if self.instant_history()?.stale {
            return Ok(());
        }
        let history = self.state.instant_history.as_ref().unwrap();
        let started = std::time::Instant::now();
        let file = anki_io::new_tempfile_in_parent_of(&path)?;
        {
            use std::io::Write;
            let mut out = zstd::Encoder::new(std::io::BufWriter::new(file.as_file()), 1)?;
            history.write_to(&mut out)?;
            out.finish()?.flush()?;
        }
        anki_io::atomic_rename(file, &path, false)?;
        tracing::debug!(
            elapsed_ms = started.elapsed().as_millis() as u64,
            "saved RWKV-Instant state"
        );
        Ok(())
    }

    /// The saved model, if it belongs to this model and is readable. Whether
    /// it still matches the review log is checked by the caller.
    fn load_instant_history(&self) -> Option<InstantHistory> {
        let path = self.instant_history_cache_path()?;
        let file = std::fs::File::open(&path).ok()?;
        let started = std::time::Instant::now();
        let result =
            zstd::Decoder::new(file).and_then(|mut input| InstantHistory::read_from(&mut input));
        match result {
            Ok(history) => {
                tracing::debug!(
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "loaded RWKV-Instant state"
                );
                Some(history)
            }
            Err(err) => {
                tracing::info!("ignoring saved RWKV-Instant state: {err}");
                None
            }
        }
    }
}

impl InstantHistory {
    fn write_to(&self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        use crate::rwkv::instant::write_u64;
        out.write_all(CACHE_MAGIC)?;
        write_u64(out, CACHE_VERSION)?;
        out.write_all(&InstantModel::fingerprint())?;
        for value in [self.day_zero, self.last_revlog_id, self.revlog_count] {
            write_u64(out, value as u64)?;
        }
        write_u64(out, self.cards.len() as u64)?;
        for (card_id, card) in &self.cards {
            for value in [*card_id, card.last_review_id, card.last_kind] {
                write_u64(out, value as u64)?;
            }
        }
        self.model.write_state(out)
    }

    fn read_from(input: &mut impl std::io::Read) -> std::io::Result<Self> {
        use crate::rwkv::instant::read_i64;
        use crate::rwkv::instant::read_u64;
        let invalid = |message| std::io::Error::new(std::io::ErrorKind::InvalidData, message);
        let mut magic = [0; 16];
        input.read_exact(&mut magic)?;
        if &magic != CACHE_MAGIC || read_u64(input)? != CACHE_VERSION {
            return Err(invalid("unknown format"));
        }
        let mut fingerprint = [0; 32];
        input.read_exact(&mut fingerprint)?;
        if fingerprint != InstantModel::fingerprint() {
            return Err(invalid("saved for a different model"));
        }
        let day_zero = read_i64(input)?;
        let last_revlog_id = read_i64(input)?;
        let revlog_count = read_i64(input)?;
        let count = read_u64(input)?;
        let mut cards = HashMap::with_capacity(count.min(1 << 24) as usize);
        for _ in 0..count {
            let card_id = read_i64(input)?;
            let last_review_id = read_i64(input)?;
            let last_kind = read_i64(input)?;
            cards.insert(
                card_id,
                CardHistory {
                    last_review_id,
                    last_kind,
                },
            );
        }
        let mut model = InstantModel::load()?;
        model.read_state(input)?;
        Ok(Self {
            model,
            day_zero,
            last_revlog_id,
            revlog_count,
            cards,
            stale: false,
            restored: true,
            checkpoints: VecDeque::new(),
        })
    }
}

/// For each card: the first review id to replay, and the id of its learning
/// start if it has one. A card's replay starts at its latest learning start
/// (a learning answer not preceded by another learning answer), or at its
/// first answer if it never had one.
fn replay_starts(rows: &[HistoryRow]) -> HashMap<i64, (i64, Option<i64>)> {
    struct Start {
        previous_kind: i64,
        first_review_id: i64,
        learning_start: Option<i64>,
    }
    let mut starts: HashMap<i64, Start> = HashMap::new();
    for row in rows {
        let is_learning = row.review_kind == 0;
        starts
            .entry(row.card_id)
            .and_modify(|start| {
                if is_learning && start.previous_kind != 0 {
                    start.learning_start = Some(row.review_id);
                }
                start.previous_kind = row.review_kind;
            })
            .or_insert(Start {
                previous_kind: row.review_kind,
                first_review_id: row.review_id,
                learning_start: is_learning.then_some(row.review_id),
            });
    }
    starts
        .into_iter()
        .map(|(card_id, start)| {
            (
                card_id,
                (
                    start.learning_start.unwrap_or(start.first_review_id),
                    start.learning_start,
                ),
            )
        })
        .collect()
}

#[cfg(test)]
mod test {
    use super::*;

    fn row(review_id: i64, card_id: i64, review_kind: i64) -> HistoryRow {
        HistoryRow {
            review_id,
            card_id,
            note_id: 1,
            deck_id: 1,
            preset_id: Some(1),
            ease: 3,
            duration_millis: 1000,
            review_kind,
        }
    }

    #[test]
    fn daylight_saving_keeps_the_replay() {
        assert!(same_day_zero(1_000_000, 1_000_000 + 3600));
        assert!(!same_day_zero(1_000_000, 1_000_000 + 3 * 3600));
    }

    fn add_answer(col: &mut Collection, card: CardId, days_ago: i64, offset: i64) -> Result<()> {
        col.storage.add_revlog_entry(
            &crate::revlog::RevlogEntry {
                id: RevlogId(TimestampMillis::now().0 - days_ago * 86_400_000 - offset),
                cid: card,
                button_chosen: 3,
                ease_factor: 2500,
                taken_millis: 4000,
                review_kind: crate::revlog::RevlogReviewKind::Review,
                ..Default::default()
            },
            false,
        )?;
        Ok(())
    }

    /// What Anki's undo of the latest entry does to the log.
    fn remove_last(col: &mut Collection) -> Result<()> {
        col.storage.db.execute(
            "delete from revlog where id = (select max(id) from revlog)",
            [],
        )?;
        Ok(())
    }

    /// A Set Due Date entry, which the model does not replay.
    fn add_set_due_date(col: &mut Collection, card: CardId, offset: i64) -> Result<()> {
        col.storage.add_revlog_entry(
            &crate::revlog::RevlogEntry {
                id: RevlogId(TimestampMillis::now().0 - offset),
                cid: card,
                button_chosen: 0,
                ease_factor: 2500,
                review_kind: crate::revlog::RevlogReviewKind::Manual,
                ..Default::default()
            },
            false,
        )?;
        Ok(())
    }

    fn review_card(col: &mut Collection, note: i64) -> Result<Card> {
        let mut card = Card::new(NoteId(note), 0, DeckId(1), 0);
        card.ctype = CardType::Review;
        card.queue = CardQueue::Review;
        col.storage.add_card(&mut card)?;
        add_answer(col, card.id, 20, 0)?;
        add_answer(col, card.id, 10, 0)?;
        Ok(card)
    }

    fn predict_all(col: &mut Collection, cards: &[Card]) -> Result<Vec<f32>> {
        let timing = col.timing_today()?;
        let queries: Vec<_> = cards
            .iter()
            .map(|card| QueryCard {
                card,
                preset_id: Some(1),
            })
            .collect();
        col.instant_history()?.predict(&queries, &timing)
    }

    /// Predictions from a full replay of the log as it stands.
    fn predict_replayed(col: &mut Collection, cards: &[Card]) -> Result<Vec<f32>> {
        col.state.instant_history = None;
        predict_all(col, cards)
    }

    #[test]
    fn undone_answers_are_taken_back_exactly() -> Result<()> {
        let mut col = Collection::new();
        let cards = vec![review_card(&mut col, 1)?, review_card(&mut col, 2)?];
        let before = predict_all(&mut col, &cards)?;

        // answers are picked up one at a time, as while reviewing
        add_answer(&mut col, cards[0].id, 0, 3000)?;
        let after_first = predict_all(&mut col, &cards)?;
        assert_ne!(after_first, before);
        add_answer(&mut col, cards[1].id, 0, 2000)?;
        add_set_due_date(&mut col, cards[1].id, 1000)?;
        predict_all(&mut col, &cards)?;

        // undoing them, newest first, puts the model back each time with no
        // replay
        remove_last(&mut col)?;
        remove_last(&mut col)?;
        assert_eq!(predict_all(&mut col, &cards)?, after_first);
        assert!(!col.instant_history()?.stale);
        remove_last(&mut col)?;
        assert_eq!(predict_all(&mut col, &cards)?, before);
        let history = col.instant_history()?;
        assert!(!history.stale);
        assert!(history.checkpoints.is_empty());
        assert_eq!(predict_replayed(&mut col, &cards)?, before);
        Ok(())
    }

    #[test]
    fn an_answer_undone_and_given_again_before_it_is_picked_up() -> Result<()> {
        let mut col = Collection::new();
        let cards = vec![review_card(&mut col, 1)?, review_card(&mut col, 2)?];
        predict_all(&mut col, &cards)?;
        add_answer(&mut col, cards[0].id, 0, 3000)?;
        predict_all(&mut col, &cards)?;
        // undo, then answer it again (a different button and time)
        remove_last(&mut col)?;
        add_answer(&mut col, cards[0].id, 0, 1000)?;
        let answered_again = predict_all(&mut col, &cards)?;
        assert!(!col.instant_history()?.stale);
        assert_eq!(predict_replayed(&mut col, &cards)?, answered_again);
        Ok(())
    }

    #[test]
    fn only_the_latest_entries_can_be_taken_back() -> Result<()> {
        let mut col = Collection::new();
        let cards = vec![review_card(&mut col, 1)?, review_card(&mut col, 2)?];
        predict_all(&mut col, &cards)?;
        // more answers than can be undone, picked up together (as after a
        // sync)
        for index in 0..UNDO_CHECKPOINTS + 2 {
            add_answer(&mut col, cards[index % 2].id, 0, 100_000 - index as i64)?;
        }
        predict_all(&mut col, &cards)?;
        assert_eq!(col.instant_history()?.checkpoints.len(), UNDO_CHECKPOINTS);
        for _ in 0..UNDO_CHECKPOINTS {
            remove_last(&mut col)?;
            predict_all(&mut col, &cards)?;
            assert!(!col.instant_history()?.stale);
        }
        let taken_back = predict_all(&mut col, &cards)?;
        // one more is from before the latest, so it needs a full replay
        let older = col
            .storage
            .get_revlog_entry(RevlogId(col.storage.db.query_row(
                "select max(id) from revlog",
                [],
                |row| row.get(0),
            )?))?
            .unwrap();
        remove_last(&mut col)?;
        assert!(col.instant_history()?.stale);
        // taking the others back one by one agreed with a full replay
        col.storage.add_revlog_entry(&older, false)?;
        assert_eq!(predict_replayed(&mut col, &cards)?, taken_back);
        Ok(())
    }

    fn add_forget(col: &mut Collection, card: CardId, days_ago: i64) -> Result<()> {
        col.storage.add_revlog_entry(
            &crate::revlog::RevlogEntry {
                id: RevlogId(TimestampMillis::now().0 - days_ago * 86_400_000),
                cid: card,
                button_chosen: 0,
                ease_factor: 0,
                taken_millis: 0,
                review_kind: crate::revlog::RevlogReviewKind::Manual,
                ..Default::default()
            },
            false,
        )?;
        Ok(())
    }

    /// Picking up new answers no longer looks the Forgets up, so this covers
    /// both halves of that: a new Forget still forces a full replay, and the
    /// answers picked up after an older one match a replay of the whole log.
    #[test]
    fn a_forget_is_replayed_and_later_answers_are_picked_up() -> Result<()> {
        let mut col = Collection::new();
        let mut card = Card::new(NoteId(1), 0, DeckId(1), 0);
        card.ctype = CardType::Review;
        card.queue = CardQueue::Review;
        col.storage.add_card(&mut card)?;
        add_answer(&mut col, card.id, 20, 0)?;
        add_answer(&mut col, card.id, 10, 0)?;
        let timing = col.timing_today()?;
        let query = [QueryCard {
            card: &card,
            preset_id: Some(1),
        }];
        let with_history = col.instant_history()?.predict(&query, &timing)?;

        // a Forget drops the card's earlier answers, which only a replay can
        // do, so the model is marked stale until one happens
        add_forget(&mut col, card.id, 5)?;
        add_answer(&mut col, card.id, 4, 0)?;
        assert!(col.instant_history()?.stale);
        assert!(col.rebuild_stale_instant_history()?);
        let forgotten = col.instant_history()?.predict(&query, &timing)?;
        assert_ne!(forgotten, with_history);

        // answers after it are picked up without replaying, and come to the
        // same state as replaying the whole log would
        add_answer(&mut col, card.id, 0, 1000)?;
        let history = col.instant_history()?;
        assert!(!history.stale);
        let picked_up = history.predict(&query, &timing)?;
        assert_ne!(picked_up, forgotten);
        col.state.instant_history = None;
        assert_eq!(col.instant_history()?.predict(&query, &timing)?, picked_up);
        Ok(())
    }

    #[test]
    fn state_is_saved_on_close_and_restored() -> Result<()> {
        let (mut col, dir) = crate::tests::open_fs_test_collection("rwkv");
        let path = col.col_path.clone();
        let mut card = Card::new(NoteId(1), 0, DeckId(1), 0);
        card.ctype = CardType::Review;
        card.queue = CardQueue::Review;
        col.storage.add_card(&mut card)?;
        add_answer(&mut col, card.id, 20, 0)?;
        add_answer(&mut col, card.id, 5, 0)?;
        let timing = col.timing_today()?;
        let query = [QueryCard {
            card: &card,
            preset_id: Some(1),
        }];
        let before = col.instant_history()?.predict(&query, &timing)?;
        assert!(!col.instant_history()?.restored);
        col.close(None)?;
        assert!(path.with_extension(CACHE_EXTENSION).exists());

        let mut col = crate::collection::CollectionBuilder::new(&path).build()?;
        let history = col.instant_history()?;
        assert!(history.restored);
        assert!(!history.stale);
        assert_eq!(history.predict(&query, &timing)?, before);

        // later answers extend the restored state
        add_answer(&mut col, card.id, 0, 1000)?;
        let history = col.instant_history()?;
        assert!(!history.stale);
        assert_ne!(history.predict(&query, &timing)?, before);

        // an undo of that answer takes it back
        remove_last(&mut col)?;
        let history = col.instant_history()?;
        assert!(!history.stale);
        assert_eq!(history.predict(&query, &timing)?, before);

        // an entry removed from before the restore marks it stale
        col.storage.db.execute(
            "delete from revlog where id = (select min(id) from revlog)",
            [],
        )?;
        assert!(col.instant_history()?.stale);

        // answers given while it is stale are still added, so the model does
        // not stop keeping up until a rebuild replaces it
        let stale_prediction = col.instant_history()?.predict(&query, &timing)?;
        add_answer(&mut col, card.id, 0, 500)?;
        let history = col.instant_history()?;
        assert!(history.stale);
        assert_ne!(history.predict(&query, &timing)?, stale_prediction);

        // a background rebuild replays the log and clears the flag
        assert!(col.rebuild_stale_instant_history()?);
        let history = col.instant_history()?;
        assert!(!history.stale && !history.restored);
        drop(dir);
        Ok(())
    }

    #[test]
    fn replay_starts_at_latest_learning_start() {
        let rows = vec![
            row(1, 10, 0),
            row(2, 10, 0),
            row(3, 10, 1),
            row(4, 20, 1),
            row(5, 10, 0),
            row(6, 10, 1),
        ];
        let starts = replay_starts(&rows);
        assert_eq!(starts[&10], (5, Some(5)));
        // no learning start: replay everything
        assert_eq!(starts[&20], (4, None));
    }
}

#[cfg(test)]
mod bench {
    use crate::prelude::*;
    use crate::revlog::RevlogEntry;
    use crate::revlog::RevlogReviewKind;

    /// cargo test --release -p anki --lib instant_history_speed -- --ignored
    /// --nocapture
    #[test]
    #[ignore]
    fn instant_history_speed() -> Result<()> {
        let (mut col, dir) = crate::tests::open_fs_test_collection("bench");
        let path = col.col_path.clone();
        let cards = 5_000;
        let reviews_per_card = 40;
        let now = TimestampMillis::now().0;
        col.transact_no_undo(|col| {
            for index in 0..cards {
                let mut card = Card::new(NoteId(index + 1), 0, DeckId(1), 0);
                card.ctype = crate::card::CardType::Review;
                card.queue = crate::card::CardQueue::Review;
                col.storage.add_card(&mut card)?;
                for review in 0..reviews_per_card {
                    col.storage.add_revlog_entry(
                        &RevlogEntry {
                            id: RevlogId(
                                now - (reviews_per_card - review) * 86_400_000 + index * 10,
                            ),
                            cid: card.id,
                            button_chosen: if review % 7 == 0 { 1 } else { 3 },
                            ease_factor: 2500,
                            taken_millis: 4000,
                            review_kind: if review == 0 {
                                RevlogReviewKind::Learning
                            } else {
                                RevlogReviewKind::Review
                            },
                            ..Default::default()
                        },
                        true,
                    )?;
                }
            }
            Ok(())
        })?;
        let started = std::time::Instant::now();
        col.instant_history()?;
        println!(
            "replayed {} reviews in {:?}",
            cards * reviews_per_card,
            started.elapsed()
        );
        let all: Vec<Card> = col.storage.get_all_cards();
        let timing = col.timing_today()?;
        let queries: Vec<_> = all
            .iter()
            .map(|card| super::QueryCard {
                card,
                preset_id: Some(1),
            })
            .collect();
        let started = std::time::Instant::now();
        let predictions = col.instant_history()?.predict(&queries, &timing)?;
        println!(
            "predicted {} cards in {:?}",
            predictions.len(),
            started.elapsed()
        );

        let started = std::time::Instant::now();
        col.close(None)?;
        let cache = path.with_extension(super::CACHE_EXTENSION);
        println!(
            "saved in {:?}: {:.1} MB",
            started.elapsed(),
            std::fs::metadata(&cache)?.len() as f64 / 1e6
        );
        let mut col = crate::collection::CollectionBuilder::new(&path).build()?;
        let started = std::time::Instant::now();
        assert!(col.instant_history()?.restored);
        println!("restored in {:?}", started.elapsed());
        drop(dir);
        Ok(())
    }
}
