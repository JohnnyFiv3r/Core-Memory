//! The judge: has a model read new beads against the beads near them, and
//! records what it says.
//!
//! The steps are those of the readers ([`crate::reader`]): a permit that
//! decides what may be shown, reads it and writes the receipt; the call;
//! validation with one repair; and a finish that records the result and
//! stores the judgment. Two things differ. A judge is shown beads of every
//! scope of a workspace that allows it, so the permit decides bead by
//! bead. And an arrow that changes what readers take as current, one that
//! replaces or withdraws, is held until a second read, made without the
//! first, gives the same arrow: a read of the bead it runs from, the beads
//! it would end, and what the first read showed between them.
//!
//! A judge is handed its work from the queue, where code put it by time
//! and by what a source names. [`Engine::judge_pair`] is the one other way
//! in: an operator names two beads, and the same judge reads the one
//! beside the other, on the same terms. Code still picks no pair.
//!
//! Nothing here logs or returns a bead's text or a model's.

use core_memory_contract::{BeadId, CallId, IdKey, ReaderRef, Sha256Digest, Timestamp};

use crate::engine::Engine;
use crate::error::{ConfigError, EngineError};
use crate::ident::{is_identifier, is_request_id};
use crate::judge::{
    Checked, Fault, JudgeConfig, Judged, MAX_PASS_OVER_TYPES, Names, RUBRIC_REV, Recording,
    Rejected, content_bytes, judge_binding_rev, judgment, render, render_check, second_judgment,
    validate, validate_check,
};
use crate::model::{BindingConfig, ModelRequest, ModelTransport, Reported, Usage};
use crate::read::repair;
use crate::reader::{DEFER_MS, Failure, LEASE_MARGIN_MS, asked_again, counted, failure};
use crate::store::{
    CallResult, HeldArrows, JudgeClaim, JudgePermit, JudgePermitRequest, JudgeSettle, JudgeWork,
    JudgmentFinish, JudgmentFinished, JudgmentWrite, LeasedBead, NominatedRead, Nomination,
    NominationClaim, NominationClaimed, NominationRecord, NominationRefusal, Purpose, Sending,
    Shown, Store, WindowOf, Withheld, WorkItem, WorkNext, WorkUpdate, tokens_in,
};

/// How far apart in time the new beads of one read may lie when the window
/// has no limit in time: half of seven days, as it was while seven days was
/// the window. Beads further apart are read in turn.
const READ_TOGETHER_WITHIN_MS: u64 = 302_400_000;

/// The code of a round, and of a bead's work, where a new bead was not read
/// because of its type.
const PASSED_OVER: &str = "passed_over";

/// What part of `max_window_beads` a window may grow by while it keeps its
/// start: a third. A window that slid by every new bead would open
/// differently at every read, and a provider that keeps what it was sent
/// would be paid for all of it each time. Kept in place, it is paid for
/// once, and starts again only when it has grown by this much.
const SPARE_PART: u32 = 3;

/// A judge ready to run: its settings and its binding, validated.
#[derive(Debug, Clone)]
pub struct CompiledJudge {
    pub settings: JudgeConfig,
    pub binding: BindingConfig,
    /// Where calls send text. What a scope consents to.
    pub destination: String,
    pub reader_ref: ReaderRef,
}

impl CompiledJudge {
    pub(crate) fn compile(
        settings: JudgeConfig,
        bindings: &[BindingConfig],
    ) -> Result<Self, ConfigError> {
        let Some(binding) = bindings.iter().find(|b| b.id == settings.binding) else {
            // What is not an identifier is not a binding's id, and may be
            // what was meant for another setting. It is not repeated.
            return Err(ConfigError::new(if is_identifier(&settings.binding) {
                format!(
                    "judge.binding `{}` is not a configured [[binding]]",
                    settings.binding
                )
            } else {
                "judge.binding is not the id of a configured [[binding]]".to_string()
            }));
        };
        binding.replies()?;
        let within = |name: &str, value: u64, least: u64, most: u64| {
            if (least..=most).contains(&value) {
                Ok(())
            } else {
                Err(ConfigError::new(format!(
                    "judge.{name} must be {least} to {most}"
                )))
            }
        };
        within("max_new_beads", u64::from(settings.max_new_beads), 1, 32)?;
        within(
            "max_window_beads",
            u64::from(settings.max_window_beads),
            1,
            400,
        )?;
        within("max_window_bytes", settings.max_window_bytes, 1, 16 << 20)?;
        within(
            "max_conflict_beads",
            u64::from(settings.max_conflict_beads),
            0,
            u64::from(settings.max_window_beads),
        )?;
        // A year in milliseconds is far more than any window, and keeps
        // sums of times well inside what a timestamp holds.
        if let Some(window_ms) = settings.window_ms {
            within("window_ms", window_ms, 1, 366 * 86_400_000)?;
        }
        within(
            "check_after_ms",
            settings.check_after_ms,
            0,
            366 * 86_400_000,
        )?;
        within(
            "max_check_later_beads",
            u64::from(settings.max_check_later_beads),
            0,
            100,
        )?;
        if settings.max_attempts == 0 {
            return Err(ConfigError::new("judge.max_attempts must be 1 or more"));
        }
        if settings.pass_over_types.len() > MAX_PASS_OVER_TYPES {
            return Err(ConfigError::new(format!(
                "judge.pass_over_types names more than {MAX_PASS_OVER_TYPES} types"
            )));
        }
        for (place, key) in settings.pass_over_types.iter().enumerate() {
            if settings.pass_over_types[..place].contains(key) {
                return Err(ConfigError::new("judge.pass_over_types names a type twice"));
            }
        }
        let needed = binding
            .timeout_ms
            .saturating_mul(2)
            .saturating_add(LEASE_MARGIN_MS);
        if settings.lease_ms < needed {
            return Err(ConfigError::new(format!(
                "judge.lease_ms must be at least {needed}: two calls of the binding's timeout, \
                 and a margin"
            )));
        }
        let rev: Sha256Digest = judge_binding_rev(binding)
            .map_err(|e| ConfigError::new(format!("cannot hash binding: {e}")))?;
        Ok(Self {
            destination: binding.destination()?,
            reader_ref: ReaderRef {
                binding_id: binding.id.clone(),
                binding_rev: rev,
                model: binding.model.clone(),
                prompt_rev: RUBRIC_REV,
            },
            binding: binding.clone(),
            settings,
        })
    }
}

/// What one round of judging did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JudgeRound {
    /// No judge is configured, or nothing is due.
    Idle,
    Handled(JudgeReport),
}

/// One read, as counts and codes. It holds no text.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct JudgeReport {
    pub workspace: String,
    /// Whether this was the second read of a held arrow.
    pub second_read: bool,
    /// New beads handed to the judge.
    pub new_beads: u32,
    /// Beads shown beside them.
    pub window_beads: u32,
    /// New beads whose judgment was stored.
    pub judged: u32,
    /// New beads that were not read as new because a reader gave them a
    /// type the judge passes over (`judge.pass_over_types`). Their work is
    /// done. Where the round made a call, they are among the beads shown
    /// beside the ones it read.
    pub passed_over: u32,
    pub verdicts: u32,
    /// Relationships written, apart from those that end currency and
    /// those of groups.
    pub edges: u32,
    /// Arrows written that replace or withdraw.
    pub chains: u32,
    /// Arrows that replace or withdraw, held for a second read.
    pub held: u32,
    /// Arrows that replace or withdraw and were not written: one of their
    /// beads was no longer current, or the source already ended beads with
    /// an arrow this one could not join, or waited with another held one.
    pub chains_dropped: u32,
    /// Groups made or added to.
    pub groups: u32,
    /// Name links written.
    pub names: u32,
    /// Name links the reply gave that could not be kept.
    pub names_rejected: u32,
    /// Verdicts not stored, because a bead was erased or its scope stopped
    /// being active while the judge was reading.
    pub dropped: u32,
    /// Model calls made.
    pub calls: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Of `input_tokens`, those read from and written to the provider's
    /// prompt cache, which it prices differently. Each is known only if
    /// every reply counted in `input_tokens` gave it: a reply that left it
    /// out did not say zero.
    pub cache_read_tokens: Reported,
    pub cache_write_tokens: Reported,
    /// Why the beads were not judged, if they were not.
    pub problem: Option<&'static str>,
    /// What was wrong with the replies this read rejected, a first reply
    /// that its repair put right included. Codes only.
    pub reply_faults: Vec<Fault>,
}

impl JudgeReport {
    fn count(&mut self, usage: &Usage) {
        self.calls += 1;
        self.input_tokens = self.input_tokens.saturating_add(usage.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(usage.output_tokens);
        self.cache_read_tokens.count(usage.cache_read_tokens);
        self.cache_write_tokens.count(usage.cache_write_tokens);
    }

    fn reject(&mut self, rejected: &Rejected) {
        for fault in &rejected.faults {
            if !self.reply_faults.contains(fault) {
                self.reply_faults.push(*fault);
            }
        }
        self.reply_faults.sort();
    }

    fn stored(&mut self, finished: JudgmentFinished, names_rejected: u32) {
        self.judged = finished.judged;
        self.verdicts = finished.verdicts;
        self.edges = finished.edges;
        self.chains = finished.chains;
        self.held = finished.held;
        self.chains_dropped = finished.chains_dropped;
        self.groups = finished.groups;
        self.names = finished.names;
        self.names_rejected = names_rejected;
        self.dropped = finished.dropped;
    }
}

/// Why nothing was sent for a nomination's read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairRefusal {
    /// A short code: `no_judge`, `bad_request_id`, `same_bead`,
    /// `judge_busy`, a [`NominationRefusal`]'s, or what a permit said
    /// (`no_consent`, `scope_not_active`, `nothing_to_show`,
    /// `over_budget`, `lease_lost`).
    pub problem: &'static str,
    /// The bead it is about, if it is about one.
    pub bead: Option<BeadId>,
}

/// What one call of [`Engine::judge_pair`] did, and what is stored for the
/// request now.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PairRound {
    /// The read, then the check, if this call made them. A request asked
    /// again makes neither.
    pub made: Vec<JudgeReport>,
    /// The receipts of the calls this call made, in order.
    pub calls: Vec<CallId>,
    /// Why nothing was sent for the read this time, if nothing was.
    pub refused: Option<PairRefusal>,
    /// What is stored for the request. `None` if it was refused before
    /// anything was stored.
    pub record: Option<NominationRecord>,
}

/// The read of a pair an operator named.
#[derive(Debug, Clone, Copy)]
struct Nominated {
    /// The ID its receipt takes, which is also the key of its work.
    call_id: CallId,
    /// The one bead shown beside the new one.
    other: [BeadId; 1],
}

/// What a read did that its report does not hold: IDs, for a caller that
/// answers for one request.
#[derive(Debug, Default)]
struct Trace {
    /// The receipts of the calls made.
    calls: Vec<CallId>,
    /// What a permit would not show, and why, when nothing was sent.
    withheld: Vec<(BeadId, Withheld)>,
}

/// One read in progress: the beads to judge and where they came from.
struct Reading<'a> {
    judge: &'a CompiledJudge,
    workspace: &'a str,
    /// The workspace's ID key, for the IDs of the beads a judge makes.
    id_key: &'a IdKey,
    purpose: Purpose,
    /// The beads handed out for this read.
    leased: Vec<LeasedBead>,
    /// The lease the claim set on them. Whatever settles their work names
    /// it, so a worker whose lease ran out changes nothing.
    lease: Timestamp,
    /// For a check: the arrows that are held, and the beads they are
    /// about.
    held: Option<&'a HeldArrows>,
    /// For a check: the most beads that followed its statement that it
    /// asks to be shown. The store shows them only for an arrow a read of
    /// the judge's own held.
    later: u32,
    /// For the read of a pair an operator named.
    nominated: Option<Nominated>,
}

/// What a valid reply says: a read's, or a check's.
enum Said {
    Read(Judged),
    Check(Checked),
}

impl Reading<'_> {
    fn item(&self, bead: BeadId) -> WorkItem {
        match (self.nominated, self.purpose) {
            // A nomination's work is one item, whichever of its beads a
            // call was not made for.
            (Some(nominated), _) => WorkItem::Nominated(nominated.call_id),
            (None, Purpose::SecondRead) => WorkItem::HeldChain(bead),
            (None, _) => WorkItem::NewBead(bead),
        }
    }

    /// What becomes of work a call was not made for, or that a call did
    /// not judge. A judge's own work goes back to the queue, to be handed
    /// out again. A nomination's is not in a queue anyone drains: it ends
    /// with its request, and the receipts say how. One that nothing was
    /// sent for may be asked again, and is then decided afresh.
    fn settled(&self, bead: BeadId, next: WorkNext, problem: &'static str) -> WorkUpdate {
        WorkUpdate {
            item: self.item(bead),
            next: if self.nominated.is_some() {
                WorkNext::Done
            } else {
                next
            },
            problem,
        }
    }

    fn attempts(&self, bead: BeadId) -> u32 {
        self.leased
            .iter()
            .find(|leased| leased.bead_id == bead)
            // A bead that was not handed out is not tried again.
            .map_or(u32::MAX, |leased| leased.attempts)
    }

    /// What becomes of a bead after a call that did not judge it: another
    /// attempt, or set aside once its attempts are spent.
    fn retry(&self, bead: BeadId, not_before: Timestamp, alone: bool) -> WorkNext {
        if self.attempts(bead) >= self.judge.settings.max_attempts {
            WorkNext::Failed
        } else {
            WorkNext::Retry { not_before, alone }
        }
    }
}

/// How one model call of a read ended, for the store.
struct Ended<'a> {
    call_id: CallId,
    result: CallResult,
    usage: Option<Usage>,
    judgment: Option<&'a JudgmentWrite>,
    /// The source of the held arrow a valid second read settles.
    settles: Option<BeadId>,
    work: Vec<WorkUpdate>,
}

/// What becomes of a new bead that may not be shown, and why.
fn withheld(reason: Withheld, now: Timestamp) -> (WorkNext, &'static str) {
    let later = WorkNext::Defer {
        not_before: now.plus_millis(DEFER_MS),
    };
    match reason {
        Withheld::ScopeNotActive => (later, "scope_not_active"),
        Withheld::NoConsent => (later, "no_consent"),
        // Erasing a bead removes its work, so this settles nothing then.
        // A live bead with nothing to show stays that way until someone
        // looks.
        Withheld::NothingToShow => (WorkNext::Failed, "nothing_to_show"),
        // Nothing is owed for it. It is asked for again only if its type
        // or the judge's setting changes and an operator queues it.
        Withheld::PassedOver => (WorkNext::Done, PASSED_OVER),
    }
}

/// How many of the new beads a permit would not show were passed over.
fn passed_over(not_shown: &[(BeadId, Withheld)]) -> u32 {
    not_shown
        .iter()
        .filter(|(_, reason)| *reason == Withheld::PassedOver)
        .count() as u32
}

impl Engine {
    /// The judge, if one is configured.
    pub fn judge(&self) -> Option<&CompiledJudge> {
        self.judge.as_ref()
    }

    /// Judges the new beads of one workspace that are due, or reads one
    /// held arrow a second time. Returns `Err` only when the store fails;
    /// everything a model or a provider does wrong is recorded and
    /// reported in the round.
    pub fn judge_once(
        &self,
        store: &mut dyn Store,
        transport: &dyn ModelTransport,
    ) -> Result<JudgeRound, EngineError> {
        let Some(judge) = &self.judge else {
            return Ok(JudgeRound::Idle);
        };
        let now = self.clock.now().truncated_to_micros();
        let claim = JudgeClaim {
            now,
            lease_until: now.plus_millis(judge.settings.lease_ms),
            max_new: judge.settings.max_new_beads,
            max_attempts: judge.settings.max_attempts,
            // Any two beads this far from one bead are within the window
            // of each other. A window with no limit in time holds whatever
            // is nearest, so beads far apart are read in turn: the later
            // one meets the earlier as a stored bead.
            within_ms: judge
                .settings
                .window_ms
                .map_or(READ_TOGETHER_WITHIN_MS, |window_ms| window_ms / 2),
            // A chunk's bead waits for its read only if something reads.
            wait_for_reads_ms: self
                .reader
                .as_ref()
                .map(|_| judge.settings.max_wait_for_reads_ms),
            check_after_ms: judge.settings.check_after_ms,
        };
        let Some(batch) = store.claim_judgment(&claim)? else {
            return Ok(JudgeRound::Idle);
        };
        let reading = match &batch.work {
            JudgeWork::Window(leased) => Reading {
                judge,
                workspace: &batch.workspace,
                id_key: &batch.id_key,
                purpose: Purpose::Judge,
                leased: leased.clone(),
                lease: claim.lease_until,
                held: None,
                later: 0,
                nominated: None,
            },
            JudgeWork::SecondRead { source, held } => Reading {
                judge,
                workspace: &batch.workspace,
                id_key: &batch.id_key,
                purpose: Purpose::SecondRead,
                leased: vec![*source],
                lease: claim.lease_until,
                held: Some(held),
                later: judge.settings.max_check_later_beads,
                nominated: None,
            },
        };
        let mut report = JudgeReport {
            workspace: batch.workspace.clone(),
            second_read: reading.held.is_some(),
            new_beads: reading.leased.len() as u32,
            ..JudgeReport::default()
        };
        self.read(
            store,
            transport,
            &reading,
            &mut report,
            &mut Trace::default(),
        )?;
        Ok(JudgeRound::Handled(report))
    }

    /// Has the judge read one pair an operator named: `nomination.bead`
    /// as the new memory, beside `nomination.other`, and no other bead.
    ///
    /// The judge, its instructions, what a reply must hold and how it is
    /// stored are those of every read. Each of the two beads is shown only
    /// while its scope is active and allows the judge's destination, the
    /// day's budget is checked, and the receipt is committed before
    /// anything is sent. An arrow that ends a bead, and a contradiction,
    /// are held for their check whatever `second_read` is set to: a pair
    /// from far apart is read without what lay between, so nothing it
    /// would change is changed on one read.
    ///
    /// A request is read once. Asked again, it makes no call for the
    /// pair, whatever became of the first, and answers from what is
    /// stored. A request that nothing was sent for, because a bead might
    /// not be shown or the budget was spent, is decided afresh when it is
    /// asked again. The same name with other beads is refused.
    ///
    /// If the read holds an arrow, its check is made here when its turn
    /// has come, and shows the same two beads and no other. A worker
    /// draining the queue makes it otherwise, and a request asked again
    /// gives it its turn while it is still owed. A statement that waits
    /// with an arrow of another read as well has one check for them all,
    /// which shows more than the pair: that one is the queue's alone, and
    /// no request makes it. No other work is taken.
    ///
    /// Returns `Err` only when the store fails.
    pub fn judge_pair(
        &self,
        store: &mut dyn Store,
        transport: &dyn ModelTransport,
        nomination: &Nomination<'_>,
    ) -> Result<PairRound, EngineError> {
        let refused = |problem: &'static str, bead: Option<BeadId>| PairRound {
            refused: Some(PairRefusal { problem, bead }),
            ..PairRound::default()
        };
        let Some(judge) = &self.judge else {
            return Ok(refused("no_judge", None));
        };
        if !is_request_id(nomination.request) {
            return Ok(refused("bad_request_id", None));
        }
        if nomination.bead == nomination.other {
            return Ok(refused("same_bead", Some(nomination.bead)));
        }
        let claim = |now: Timestamp| NominationClaim {
            nomination: *nomination,
            now,
            lease_until: now.plus_millis(judge.settings.lease_ms),
            max_attempts: judge.settings.max_attempts,
        };
        let mut round = PairRound::default();
        let mut trace = Trace::default();

        // ---- the read ----
        let asked = claim(self.clock.now().truncated_to_micros());
        match store.claim_nomination(&asked)? {
            NominationClaimed::Leased { call_id, id_key } => {
                let reading = Reading {
                    judge,
                    workspace: nomination.workspace,
                    id_key: &id_key,
                    purpose: Purpose::PairRead,
                    leased: vec![LeasedBead {
                        bead_id: nomination.bead,
                        attempts: 1,
                    }],
                    lease: asked.lease_until,
                    held: None,
                    later: 0,
                    nominated: Some(Nominated {
                        call_id,
                        other: [nomination.other],
                    }),
                };
                let mut report = JudgeReport {
                    workspace: nomination.workspace.to_string(),
                    new_beads: 1,
                    ..JudgeReport::default()
                };
                self.read(store, transport, &reading, &mut report, &mut trace)?;
                if report.calls == 0 {
                    // Nothing was sent: a permit was refused.
                    round.refused = Some(PairRefusal {
                        problem: report.problem.unwrap_or("not_permitted"),
                        bead: trace.withheld.first().map(|(bead, _)| *bead),
                    });
                }
                round.made.push(report);
            }
            NominationClaimed::Read | NominationClaimed::InProgress => {}
            NominationClaimed::Busy => {
                round.refused = Some(PairRefusal {
                    problem: "judge_busy",
                    bead: None,
                });
            }
            NominationClaimed::Refused(why) => {
                let mut round = refused(why.as_str(), why.bead());
                // A request that was written down before a bead of it was
                // erased still has what was stored under it. What a name
                // given to two other beads holds is that pair's, and is
                // not shown for this one.
                if !matches!(
                    why,
                    NominationRefusal::UnknownWorkspace | NominationRefusal::RequestReused
                ) {
                    round.record =
                        store.nomination(nomination.workspace, nomination.request, asked.now)?;
                }
                return Ok(round);
            }
        }

        // ---- the check of what it held ----
        // Handed out only while the statement waits with the arrow this
        // request's read held and with no other, so the check shows the
        // two beads again. It asks for nothing that followed them: every
        // call a request makes is its pair and no other bead.
        let asked = claim(self.clock.now().truncated_to_micros());
        if let Some(batch) = store.claim_nominated_check(&asked)?
            && let JudgeWork::SecondRead { source, held } = &batch.work
        {
            let reading = Reading {
                judge,
                workspace: &batch.workspace,
                id_key: &batch.id_key,
                purpose: Purpose::SecondRead,
                leased: vec![*source],
                lease: asked.lease_until,
                held: Some(held),
                later: 0,
                nominated: None,
            };
            let mut report = JudgeReport {
                workspace: batch.workspace.clone(),
                second_read: true,
                new_beads: 1,
                ..JudgeReport::default()
            };
            self.read(store, transport, &reading, &mut report, &mut trace)?;
            round.made.push(report);
        }

        round.calls = trace.calls;
        round.record = store.nomination(
            nomination.workspace,
            nomination.request,
            self.clock.now().truncated_to_micros(),
        )?;
        Ok(round)
    }

    fn read(
        &self,
        store: &mut dyn Store,
        transport: &dyn ModelTransport,
        reading: &Reading<'_>,
        report: &mut JudgeReport,
        trace: &mut Trace,
    ) -> Result<(), EngineError> {
        let judge = reading.judge;
        let settings = &judge.settings;
        let reply_tokens = u64::from(judge.binding.max_output_tokens);
        let costs = |request: &ModelRequest, shown: &Shown| {
            let bytes = content_bytes(shown);
            // A call that would show nothing is not made.
            (bytes > 0).then(|| Sending {
                bytes,
                reserved_tokens: reply_tokens
                    + tokens_in((request.system.len() + request.user.len()) as u64),
            })
        };
        let new: Vec<BeadId> = reading.leased.iter().map(|bead| bead.bead_id).collect();
        // A check has instructions and a reply of its own.
        let max_output_tokens = judge.binding.max_output_tokens;
        let ask = |shown: &Shown| match reading.held {
            Some(_) => render_check(shown, max_output_tokens),
            None => render(shown, max_output_tokens),
        };
        let read_reply = |reply: &str, shown: &Shown, names: Names| match reading.held {
            Some(_) => validate_check(reply, shown).map(Said::Check),
            None => validate(reply, shown, names).map(Said::Read),
        };
        let held_beads = reading.held.map(HeldArrows::beads).unwrap_or_default();
        let window = match (reading.held, &reading.nominated) {
            (Some(_), _) => WindowOf::Held {
                about: &held_beads,
                later: reading.later,
            },
            // The one bead the operator named, and no other: code adds
            // nothing to a pair it did not pick.
            (None, Some(nominated)) => WindowOf::These(&nominated.other),
            (None, None) => WindowOf::Near {
                within_ms: settings.window_ms,
                max_beads: settings.max_window_beads,
                spare_beads: settings.max_window_beads / SPARE_PART,
                max_bytes: settings.max_window_bytes,
                conflict_beads: settings.max_conflict_beads,
            },
        };
        let nominated = reading.nominated.map(|nominated| NominatedRead {
            call_id: nominated.call_id,
            lease: reading.lease,
        });

        // ---- first call ----
        let now = self.clock.now().truncated_to_micros();
        let request = JudgePermitRequest {
            workspace: reading.workspace,
            purpose: reading.purpose,
            nominated,
            new: &new,
            window,
            pass_over: &settings.pass_over_types,
            destination: &judge.destination,
            reader: &judge.reader_ref,
            attempt: 1,
            repairs: None,
            sending: &|shown| costs(&ask(shown), shown),
            budget: judge.binding.budget,
            at: now,
            lease: reading.lease,
            request_id_header: judge.binding.request_id_header.as_deref(),
        };
        // A permit the store could not give for a moment, as when another
        // transaction held the workspace past the lock timeout, wrote
        // nothing: its transaction rolled back. Asking again writes one
        // receipt, as asking once would have.
        let permit = asked_again(|| store.permit_judgment(&request))?;
        let (call_id, shown, not_shown) = match permit {
            JudgePermit::Granted {
                call_id,
                shown,
                withheld,
            } => (call_id, shown, withheld),
            refused => {
                return self.put_off(store, reading, &refused, &new, false, report, trace);
            }
        };
        trace.calls.push(call_id);
        report.window_beads = shown.window.len() as u32;
        report.passed_over = passed_over(&not_shown);
        // New beads that may not be shown are settled with the first call.
        let mut aside: Vec<WorkUpdate> = not_shown
            .iter()
            .map(|(bead, reason)| {
                let (next, problem) = withheld(*reason, now);
                reading.settled(*bead, next, problem)
            })
            .collect();
        let shown_new: Vec<BeadId> = shown.new.iter().map(|bead| bead.bead_id).collect();
        let shown_window: Vec<BeadId> = shown.window.iter().map(|bead| bead.bead_id).collect();

        let request = ask(&shown);
        let response = match transport.send(&judge.binding, &request, Some(call_id)) {
            Ok(response) => response,
            Err(e) => {
                report.calls += 1;
                let failed = failure(&e, settings.retry_backoff_ms);
                aside.extend(self.after_failure(reading, &shown_new, &failed));
                report.problem = Some(failed.problem);
                self.finish_judgment(
                    store,
                    reading,
                    Ended {
                        call_id,
                        result: failed.result,
                        usage: None,
                        judgment: None,
                        settles: None,
                        work: aside,
                    },
                )?;
                return Ok(());
            }
        };
        report.count(&response.usage);
        let rejected = match read_reply(&response.text, &shown, Names::MustBeFound) {
            Ok(said) => {
                return self.store_judgment(
                    store,
                    reading,
                    (call_id, response.usage),
                    (&shown, &said),
                    aside,
                    report,
                );
            }
            Err(rejected) => rejected,
        };
        report.reject(&rejected);
        // The reply is recorded as rejected. The work stays in hand for
        // the repair, which is a call of its own.
        self.finish_judgment(
            store,
            reading,
            Ended {
                call_id,
                result: CallResult::Rejected,
                usage: Some(response.usage),
                judgment: None,
                settles: None,
                work: aside,
            },
        )?;

        // ---- the one repair ----
        let repair_request = repair(&request, &response.text, &rejected.problems);
        let request = JudgePermitRequest {
            workspace: reading.workspace,
            purpose: reading.purpose,
            nominated,
            new: &shown_new,
            // The same beads again, and no others.
            window: WindowOf::These(&shown_window),
            pass_over: &settings.pass_over_types,
            destination: &judge.destination,
            reader: &judge.reader_ref,
            attempt: 2,
            repairs: Some(call_id),
            // The repair talks about the beads of the first call. If one
            // of them may no longer be shown, nothing is sent.
            sending: &|again| {
                (*again == shown)
                    .then(|| costs(&repair_request, again))
                    .flatten()
            },
            budget: judge.binding.budget,
            at: self.clock.now().truncated_to_micros(),
            lease: reading.lease,
            request_id_header: judge.binding.request_id_header.as_deref(),
        };
        // A permit the store could not give for a moment, as when another
        // transaction held the workspace past the lock timeout, wrote
        // nothing: its transaction rolled back. Asking again writes one
        // receipt, as asking once would have.
        let permit = asked_again(|| store.permit_judgment(&request))?;
        let repair_call = match permit {
            JudgePermit::Granted { call_id, .. } => call_id,
            // The beads that were withheld from the first call were
            // settled with it.
            refused => {
                return self.put_off(store, reading, &refused, &shown_new, true, report, trace);
            }
        };
        trace.calls.push(repair_call);
        let response = match transport.send(&judge.binding, &repair_request, Some(repair_call)) {
            Ok(response) => response,
            Err(e) => {
                report.calls += 1;
                let failed = failure(&e, settings.retry_backoff_ms).after_a_call();
                report.problem = Some(failed.problem);
                self.finish_judgment(
                    store,
                    reading,
                    Ended {
                        call_id: repair_call,
                        result: failed.result,
                        usage: None,
                        judgment: None,
                        settles: None,
                        work: self.after_failure(reading, &shown_new, &failed),
                    },
                )?;
                return Ok(());
            }
        };
        report.count(&response.usage);
        match read_reply(&response.text, &shown, Names::DropUnfound) {
            Ok(said) => self.store_judgment(
                store,
                reading,
                (repair_call, response.usage),
                (&shown, &said),
                Vec::new(),
                report,
            ),
            Err(rejected) => {
                report.reject(&rejected);
                // Twice invalid. Each bead is judged on its own from now
                // on, so one the model cannot answer for holds no other
                // back.
                let not_before = self
                    .clock
                    .now()
                    .truncated_to_micros()
                    .plus_millis(settings.retry_backoff_ms);
                let work = shown_new
                    .iter()
                    .map(|bead| {
                        reading.settled(
                            *bead,
                            reading.retry(*bead, not_before, true),
                            "reply_invalid",
                        )
                    })
                    .collect();
                report.problem = Some("reply_invalid");
                self.finish_judgment(
                    store,
                    reading,
                    Ended {
                        call_id: repair_call,
                        result: CallResult::Rejected,
                        usage: Some(response.usage),
                        judgment: None,
                        settles: None,
                        work,
                    },
                )?;
                Ok(())
            }
        }
    }

    /// Stores what a valid reply says.
    fn store_judgment(
        &self,
        store: &mut dyn Store,
        reading: &Reading<'_>,
        (call_id, usage): (CallId, Usage),
        (shown, said): (&Shown, &Said),
        work: Vec<WorkUpdate>,
        report: &mut JudgeReport,
    ) -> Result<(), EngineError> {
        let id_key = reading.id_key;
        // A check is read as one only where arrows are held. With none
        // held it would settle nothing.
        let nothing_held = HeldArrows::default();
        let (write, settles, names_rejected) = match said {
            Said::Check(checked) => (
                second_judgment(shown, checked, reading.held.unwrap_or(&nothing_held)),
                shown.new.first().map(|source| source.bead_id),
                0,
            ),
            Said::Read(judged) => (
                judgment(
                    shown,
                    judged,
                    Recording {
                        id_key,
                        // A pair an operator named is read without what
                        // lay between its two beads. Nothing it would
                        // change is changed on that one read.
                        hold: reading.judge.settings.second_read || reading.nominated.is_some(),
                    },
                ),
                None,
                judged.names_rejected,
            ),
        };
        let finished = self.finish_judgment(
            store,
            reading,
            Ended {
                call_id,
                result: CallResult::Accepted,
                usage: Some(usage),
                judgment: Some(&write),
                settles,
                work,
            },
        )?;
        report.stored(finished, names_rejected);
        Ok(())
    }

    /// What becomes of the beads a call was made for and did not judge.
    fn after_failure(
        &self,
        reading: &Reading<'_>,
        shown_new: &[BeadId],
        failed: &Failure,
    ) -> Vec<WorkUpdate> {
        let not_before = self
            .clock
            .now()
            .truncated_to_micros()
            .plus_millis(failed.wait_ms);
        // The model declined, or the request does not fit. With one new
        // bead the same request would get the same answer, so the bead is
        // set aside at once. With several, each is tried alone.
        let declined_alone = failed.result == CallResult::Refused && shown_new.len() == 1;
        shown_new
            .iter()
            .map(|bead| {
                let next = if !failed.counts {
                    // Turned away before anything was read, for a reason
                    // that passes by itself: put off, its attempt given
                    // back.
                    WorkNext::Defer { not_before }
                } else if declined_alone {
                    WorkNext::Failed
                } else {
                    reading.retry(*bead, not_before, failed.alone)
                };
                reading.settled(*bead, next, failed.problem)
            })
            .collect()
    }

    /// Settles the work of `beads`, for which a permit was refused.
    /// `called` says that a call was already made for them in this round,
    /// so that the attempt counts.
    #[allow(clippy::too_many_arguments)]
    fn put_off(
        &self,
        store: &mut dyn Store,
        reading: &Reading<'_>,
        refused: &JudgePermit,
        beads: &[BeadId],
        called: bool,
        report: &mut JudgeReport,
        trace: &mut Trace,
    ) -> Result<(), EngineError> {
        if let JudgePermit::NothingToJudge(not_shown) | JudgePermit::NothingToCompare(not_shown) =
            refused
        {
            trace.withheld.clone_from(not_shown);
            // Before any call: a repair is asked for beads that were shown.
            if !called {
                report.passed_over = passed_over(not_shown);
            }
        }
        let now = self.clock.now().truncated_to_micros();
        let backoff = now.plus_millis(reading.judge.settings.retry_backoff_ms);
        let all =
            |next: WorkNext, problem: &'static str| -> Vec<(BeadId, WorkNext, &'static str)> {
                beads.iter().map(|bead| (*bead, next, problem)).collect()
            };
        let settled = match refused {
            // A bead of the first call may no longer be shown, so the
            // repair, which talks about all of them, is not sent. What is
            // left is judged afresh later.
            JudgePermit::NothingToJudge(_) | JudgePermit::Unsendable if called => all(
                WorkNext::Defer {
                    not_before: backoff,
                },
                "batch_changed",
            ),
            // A second read shows the held arrow's beads together or not
            // at all. The source waits, whichever of them may not be shown.
            JudgePermit::NothingToJudge(not_shown) if reading.held.is_some() => {
                let (next, problem) = not_shown.first().map_or(
                    (
                        WorkNext::Defer {
                            not_before: backoff,
                        },
                        "batch_changed",
                    ),
                    |(_, reason)| withheld(*reason, now),
                );
                all(next, problem)
            }
            JudgePermit::NothingToJudge(not_shown) => not_shown
                .iter()
                .map(|(bead, reason)| {
                    let (next, problem) = withheld(*reason, now);
                    (*bead, next, problem)
                })
                .collect(),
            // No pair to read: the one bead that may be shown is settled
            // without a call, and meets later beads when theirs come.
            JudgePermit::NothingToCompare(not_shown) => beads
                .iter()
                .map(|bead| {
                    match not_shown
                        .iter()
                        .find(|(withheld_bead, _)| withheld_bead == bead)
                    {
                        Some((_, reason)) => {
                            let (next, problem) = withheld(*reason, now);
                            (*bead, next, problem)
                        }
                        None => (*bead, WorkNext::Done, "nothing_to_compare"),
                    }
                })
                .collect(),
            // A day's budget comes back at the next UTC midnight.
            JudgePermit::OverBudget => all(
                WorkNext::Defer {
                    not_before: now.next_utc_midnight(),
                },
                "over_budget",
            ),
            // Before any call this means there is nothing to show at all.
            JudgePermit::Unsendable => all(WorkNext::Failed, "nothing_to_show"),
            JudgePermit::Granted { .. } => Vec::new(),
        };
        // Why no call was made. A bead that was passed over is counted on
        // its own, so where another had no pair to read, that is the
        // reason given.
        let done = |passed: bool| {
            settled.iter().find(|(_, next, problem)| {
                *next == WorkNext::Done && (*problem == PASSED_OVER) == passed
            })
        };
        report.problem = done(false)
            .or(done(true))
            .or(settled.first())
            .map(|(_, _, problem)| *problem);
        // A nomination's permit names no bead when its work is no longer
        // the caller's: its lease ran out and another took the request.
        if settled.is_empty() && reading.nominated.is_some() {
            report.problem = Some("lease_lost");
        }
        let work: Vec<WorkUpdate> = settled
            .into_iter()
            .map(|(bead, next, problem)| {
                let next = if called {
                    counted(
                        next,
                        reading.attempts(bead),
                        reading.judge.settings.max_attempts,
                    )
                } else {
                    next
                };
                reading.settled(bead, next, problem)
            })
            .collect();
        store.settle_judgment(&JudgeSettle {
            lease: reading.lease,
            work: &work,
        })?;
        Ok(())
    }

    fn finish_judgment(
        &self,
        store: &mut dyn Store,
        reading: &Reading<'_>,
        ended: Ended<'_>,
    ) -> Result<JudgmentFinished, EngineError> {
        let at = self.clock.now().truncated_to_micros();
        let finish = JudgmentFinish {
            call_id: ended.call_id,
            workspace: reading.workspace,
            lease: reading.lease,
            result: ended.result,
            usage: ended.usage,
            judgment: ended.judgment,
            settles: ended.settles,
            reader: &reading.judge.reader_ref,
            work: &ended.work,
            at,
            // Naming a pair asks for its check now, as a maintenance pass
            // may for any check: its statement was stored before it was
            // named. A longer wait the statement's check already has is
            // kept by the store.
            check_not_before: match reading.nominated {
                Some(_) => at,
                None => at.plus_millis(reading.judge.settings.check_after_ms),
            },
        };
        // The store records the end of a call once, so a store that is
        // busy for a moment can be asked again.
        Ok(asked_again(|| store.finish_judgment(&finish))?)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::model::Usage;
    use crate::{Engine, EngineConfig, ManualClock};

    #[test]
    fn a_read_knows_a_cache_count_only_if_every_reply_gave_it() {
        let reply = |read, written| Usage {
            input_tokens: 500,
            output_tokens: 40,
            cache_read_tokens: read,
            cache_write_tokens: written,
        };
        let mut report = super::JudgeReport::default();
        assert_eq!(report.cache_read_tokens.known(), None);
        // A first read of the instructions: none read from the cache, all
        // of them written to it. Both are counts.
        report.count(&reply(Some(0), Some(450)));
        assert_eq!(
            (
                report.cache_read_tokens.known(),
                report.cache_write_tokens.known()
            ),
            (Some(0), Some(450))
        );
        // The repair's reply says what it read and not what it wrote.
        report.count(&reply(Some(450), None));
        assert_eq!(
            (
                report.cache_read_tokens.known(),
                report.cache_write_tokens.known()
            ),
            (Some(450), None)
        );
        assert_eq!((report.calls, report.input_tokens), (2, 1_000));
    }

    fn engine(judge: &str, binding: &str) -> Result<Engine, String> {
        let config: EngineConfig = toml::from_str(&format!(
            r#"
[judge]
{judge}

[[binding]]
id = "careful"
provider = "stand-in"
endpoint = "https://judge.example.com/v1"
model = "stand-in-1"
max_output_tokens = 2000
{binding}
"#
        ))
        .map_err(|e| e.to_string())?;
        Engine::new(config, Arc::new(ManualClock::at_unix_millis(0))).map_err(|e| e.to_string())
    }

    #[test]
    fn a_judge_passes_over_only_types_of_the_vocabulary() {
        const VOCABULARY: &str = r#"
[vocabulary]
id = "acme.types"
types = [{ key = "decision", rev = 1 }, { key = "social", rev = 1 }]
"#;
        let with = |vocabulary: &str, types: &str| -> Result<Engine, String> {
            let config: EngineConfig = toml::from_str(&format!(
                r#"{vocabulary}
[judge]
binding = "careful"
pass_over_types = {types}

[[binding]]
id = "careful"
provider = "stand-in"
endpoint = "https://judge.example.com/v1"
model = "stand-in-1"
max_output_tokens = 2000
"#
            ))
            .map_err(|e| e.to_string())?;
            Engine::new(config, Arc::new(ManualClock::at_unix_millis(0))).map_err(|e| e.to_string())
        };
        // Nothing is passed over unless a config says so.
        let plain = engine(r#"binding = "careful""#, "").unwrap();
        assert!(plain.judge().unwrap().settings.pass_over_types.is_empty());
        let told = with(VOCABULARY, r#"["social"]"#).unwrap();
        assert_eq!(told.judge().unwrap().settings.pass_over_types, ["social"]);
        // The list says which beads are read. It is no part of the judge
        // a reading is recorded as made by: nothing is read again because
        // the list changed.
        assert_eq!(
            told.judge().unwrap().reader_ref,
            plain.judge().unwrap().reader_ref
        );

        // A type that no reader can give would pass nothing over, and say
        // nothing of it.
        let refused = |vocabulary: &str, types: &str| with(vocabulary, types).unwrap_err();
        assert!(refused(VOCABULARY, r#"["smalltalk"]"#).contains(
            "judge.pass_over_types names `smalltalk`, which is not a type of the \
                 [vocabulary]"
        ));
        assert!(
            refused("", r#"["social"]"#).contains("judge.pass_over_types needs a [vocabulary]")
        );
        assert!(
            refused(VOCABULARY, r#"["social", "social"]"#)
                .contains("judge.pass_over_types names a type twice")
        );
        let many: Vec<String> = (0..17).map(|n| format!("\"t{n}\"")).collect();
        assert!(
            refused(VOCABULARY, &format!("[{}]", many.join(", ")))
                .contains("judge.pass_over_types names more than 16 types")
        );
        // What could not be a type's key is not repeated.
        let stray = refused(VOCABULARY, r#"["host=db password = hunter2"]"#);
        assert!(
            stray.contains("judge.pass_over_types names what is not a type"),
            "{stray}"
        );
        assert!(!stray.contains("hunter2"), "{stray}");
    }

    #[test]
    fn a_judge_needs_a_binding_and_settings_that_can_work() {
        let ok = engine(r#"binding = "careful""#, "").unwrap();
        let judge = ok.judge().unwrap();
        assert_eq!(judge.destination, "judge.example.com");
        assert_eq!(judge.reader_ref.binding_id, "careful");
        // It needs no vocabulary and no reader: it is shown what there is.
        assert!(ok.vocabulary().is_none() && ok.reader().is_none());
        // An arrow that changes what is current is read twice by default.
        assert!(judge.settings.second_read);
        assert_eq!(
            (
                judge.settings.max_new_beads,
                judge.settings.max_window_beads
            ),
            (8, 48)
        );
        // How many memories are shown is the only limit on how far back
        // they lie, unless a limit in time is set.
        assert_eq!(judge.settings.window_ms, None);
        let limited = engine("binding = \"careful\"\nwindow_ms = 604800000", "").unwrap();
        assert_eq!(
            limited.judge().unwrap().settings.window_ms,
            Some(604_800_000)
        );

        let refused = |judge: &str, binding: &str| engine(judge, binding).unwrap_err();
        assert!(
            refused(r#"binding = "hasty""#, "")
                .contains("judge.binding `hasty` is not a configured [[binding]]")
        );
        for (setting, problem) in [
            ("max_new_beads = 0", "judge.max_new_beads must be 1 to 32"),
            ("max_new_beads = 33", "judge.max_new_beads must be 1 to 32"),
            (
                "max_window_beads = 0",
                "judge.max_window_beads must be 1 to 400",
            ),
            ("max_window_bytes = 0", "judge.max_window_bytes"),
            ("window_ms = 0", "judge.window_ms"),
            (
                "check_after_ms = 31622400001",
                "judge.check_after_ms must be 0 to 31622400000",
            ),
            (
                "max_check_later_beads = 101",
                "judge.max_check_later_beads must be 0 to 100",
            ),
            (
                "max_conflict_beads = 49",
                "judge.max_conflict_beads must be 0 to 48",
            ),
            ("max_attempts = 0", "judge.max_attempts"),
        ] {
            let said = refused(&format!("binding = \"careful\"\n{setting}"), "");
            assert!(said.contains(problem), "{setting}: {said}");
        }
        // A call may take 200 s, and a rejected reply is repaired once.
        assert!(refused(r#"binding = "careful""#, "timeout_ms = 200000").contains("lease_ms"));
        // With nothing set, a call has two minutes: a read's reply can
        // take most of that. Two such calls and a margin fit the default
        // lease, and a lease set shorter than they need is refused.
        assert_eq!(judge.binding.timeout_ms, 120_000);
        assert_eq!(judge.settings.lease_ms, 300_000);
        assert!(engine("binding = \"careful\"\nlease_ms = 250000", "").is_ok());
        assert!(
            refused("binding = \"careful\"\nlease_ms = 249999", "")
                .contains("judge.lease_ms must be at least 250000")
        );
        // A setting it does not have is refused, not ignored.
        assert!(refused("binding = \"careful\"\nbatch_size = 4", "").contains("unknown field"));
        // What is put where the binding's id belongs is not repeated
        // unless it could be one.
        let stray = refused(r#"binding = "host=db user=engine password = hunter2""#, "");
        assert!(stray.contains("is not the id of a configured"), "{stray}");
        assert!(!stray.contains("hunter2"), "{stray}");
    }
}
