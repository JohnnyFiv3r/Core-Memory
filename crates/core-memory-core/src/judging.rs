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
//! A judge may have a triage: a cheaper binding that is asked one question
//! of the new beads before the read, whether each says anything a judge
//! should read for. A bead it sets aside is passed over. It stays stored
//! and searched, is shown beside later beads and may be related by their
//! reads, and is not given a read of its own. A triage that cannot be
//! asked, or whose reply cannot be read, sets nothing aside.
//!
//! Nothing here logs or returns a bead's text or a model's.

use core_memory_contract::{BeadId, CallId, ReaderRef, Sha256Digest, Timestamp};

use crate::engine::Engine;
use crate::error::{ConfigError, EngineError};
use crate::ident::is_identifier;
use crate::judge::{
    Checked, Fault, JudgeConfig, Judged, Names, RUBRIC_REV, Recording, Rejected, TRIAGE_REV,
    content_bytes, judge_binding_rev, judgment, render, render_check, render_triage,
    second_judgment, triage_binding_rev, validate, validate_check, validate_triage,
};
use crate::model::{BindingConfig, ModelRequest, ModelTransport, Usage};
use crate::read::repair;
use crate::reader::{DEFER_MS, Failure, LEASE_MARGIN_MS, asked_again, counted, failure};
use crate::store::{
    CallResult, HeldArrows, JudgeBatch, JudgeClaim, JudgePermit, JudgePermitRequest, JudgeSettle,
    JudgeWork, JudgmentFinish, JudgmentFinished, JudgmentWrite, LeasedBead, Purpose, Sending,
    Shown, Store, TriageFinish, TriageWrite, WindowOf, Withheld, WorkItem, WorkNext, WorkUpdate,
    tokens_in,
};

/// How far apart in time the new beads of one read may lie when the window
/// has no limit in time: half of seven days, as it was while seven days was
/// the window. Beads further apart are read in turn.
const READ_TOGETHER_WITHIN_MS: u64 = 302_400_000;

/// A judge ready to run: its settings and its binding, validated.
#[derive(Debug, Clone)]
pub struct CompiledJudge {
    pub settings: JudgeConfig,
    pub binding: BindingConfig,
    /// Where calls send text. What a scope consents to.
    pub destination: String,
    pub reader_ref: ReaderRef,
    /// What sorts new beads before the read, if anything does.
    pub triage: Option<CompiledTriage>,
}

/// A triage ready to run: the binding that sorts new beads before the
/// judge reads them, validated.
#[derive(Debug, Clone)]
pub struct CompiledTriage {
    pub binding: BindingConfig,
    /// Where its calls send text. A scope consents to it as it does to the
    /// judge's: a bead of a scope that has not is not sorted, and is read.
    pub destination: String,
    pub reader_ref: ReaderRef,
}

impl CompiledJudge {
    /// How long claimed beads are reserved for one worker: the lease that
    /// is set, and with a triage the time its one call may take.
    pub fn lease_ms(&self) -> u64 {
        self.settings.lease_ms.saturating_add(
            self.triage
                .as_ref()
                .map_or(0, |triage| triage.binding.timeout_ms),
        )
    }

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
        within(
            "max_triage_context_beads",
            u64::from(settings.max_triage_context_beads),
            1,
            16,
        )?;
        let triage = match &settings.triage_binding {
            None => None,
            Some(id) => {
                let Some(sorter) = bindings.iter().find(|b| &b.id == id) else {
                    return Err(ConfigError::new(if is_identifier(id) {
                        format!("judge.triage_binding `{id}` is not a configured [[binding]]")
                    } else {
                        "judge.triage_binding is not the id of a configured [[binding]]".to_string()
                    }));
                };
                sorter.replies()?;
                let rev: Sha256Digest = triage_binding_rev(sorter)
                    .map_err(|e| ConfigError::new(format!("cannot hash binding: {e}")))?;
                Some(CompiledTriage {
                    destination: sorter.destination()?,
                    reader_ref: ReaderRef {
                        binding_id: sorter.id.clone(),
                        binding_rev: rev,
                        model: sorter.model.clone(),
                        prompt_rev: TRIAGE_REV,
                    },
                    binding: sorter.clone(),
                })
            }
        };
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
            triage,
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
    /// New beads handed out for this round.
    pub new_beads: u32,
    /// Of them, those a triage sorted before the read.
    pub sorted: u32,
    /// Of those, the ones it set aside, which were passed over: they are
    /// stored and searched and shown beside later beads, and were not
    /// read as new.
    pub passed_over: u32,
    /// Beads shown beside them.
    pub window_beads: u32,
    /// New beads whose judgment was stored.
    pub judged: u32,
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
    /// prompt cache, which it prices differently.
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// Why the beads were not judged, if they were not.
    pub problem: Option<&'static str>,
    /// What was wrong with the replies this read rejected, a first reply
    /// that its repair put right included. Codes only.
    pub reply_faults: Vec<Fault>,
    /// The calls of the triage and what they used. They are another
    /// binding's, at another price, so they are counted apart from the
    /// judge's above.
    pub triage_calls: u32,
    pub triage_input_tokens: u64,
    pub triage_output_tokens: u64,
    /// Why a triage that is configured sorted nothing in this round, if it
    /// did not. Every bead was then handed to the judge.
    pub triage_problem: Option<&'static str>,
}

impl JudgeReport {
    fn count(&mut self, usage: &Usage) {
        self.calls += 1;
        self.input_tokens = self.input_tokens.saturating_add(usage.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(usage.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(usage.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(usage.cache_write_tokens);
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

/// One read in progress: the beads to judge and where they came from.
struct Reading<'a> {
    judge: &'a CompiledJudge,
    batch: &'a JudgeBatch,
    purpose: Purpose,
    /// The beads handed out for this read.
    leased: Vec<LeasedBead>,
    /// The lease the claim set on them. Whatever settles their work names
    /// it, so a worker whose lease ran out changes nothing.
    lease: Timestamp,
    /// For a check: the arrows that are held, and the beads they are
    /// about.
    held: Option<&'a HeldArrows>,
}

/// What a valid reply says: a read's, or a check's.
enum Said {
    Read(Judged),
    Check(Checked),
}

impl Reading<'_> {
    fn item(&self, bead: BeadId) -> WorkItem {
        match self.purpose {
            Purpose::SecondRead => WorkItem::HeldChain(bead),
            _ => WorkItem::NewBead(bead),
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
    }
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
    ///
    /// `transport` makes the calls of the judge's binding, and `triage`
    /// those of its triage's, if it has one. A judge with a triage and no
    /// transport for it reads every bead, and the round says so.
    pub fn judge_once(
        &self,
        store: &mut dyn Store,
        transport: &dyn ModelTransport,
        triage: Option<&dyn ModelTransport>,
    ) -> Result<JudgeRound, EngineError> {
        let Some(judge) = &self.judge else {
            return Ok(JudgeRound::Idle);
        };
        let now = self.clock.now().truncated_to_micros();
        let claim = JudgeClaim {
            now,
            lease_until: now.plus_millis(judge.lease_ms()),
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
        let mut report = JudgeReport {
            workspace: batch.workspace.clone(),
            ..JudgeReport::default()
        };
        let reading = match &batch.work {
            JudgeWork::Window(leased) => {
                report.new_beads = leased.len() as u32;
                let leased = match &judge.triage {
                    Some(sorter) => self.sort(
                        store,
                        triage,
                        (judge, sorter),
                        (&batch, leased, claim.lease_until),
                        &mut report,
                    )?,
                    None => leased.clone(),
                };
                if leased.is_empty() {
                    // Every bead was passed over, so there is nothing to
                    // read. Their work is done.
                    report.problem = Some("passed_over");
                    return Ok(JudgeRound::Handled(report));
                }
                Reading {
                    judge,
                    batch: &batch,
                    purpose: Purpose::Judge,
                    leased,
                    lease: claim.lease_until,
                    held: None,
                }
            }
            JudgeWork::SecondRead { source, held } => {
                report.second_read = true;
                report.new_beads = 1;
                Reading {
                    judge,
                    batch: &batch,
                    purpose: Purpose::SecondRead,
                    leased: vec![*source],
                    lease: claim.lease_until,
                    held: Some(held),
                }
            }
        };
        self.read(store, transport, &reading, &mut report)?;
        Ok(JudgeRound::Handled(report))
    }

    /// Has the triage sort the beads that were handed out for the first
    /// time, and returns the beads the judge is to read: every bead but
    /// those passed over.
    ///
    /// Nothing a triage does can lose a bead its read. If it may not be
    /// asked, its call fails or its reply cannot be read, nothing is set
    /// aside and the round says why. Its reply is not repaired: the judge
    /// reading a few beads it need not have costs less than asking again.
    fn sort(
        &self,
        store: &mut dyn Store,
        transport: Option<&dyn ModelTransport>,
        (judge, triage): (&CompiledJudge, &CompiledTriage),
        (batch, leased, lease): (&JudgeBatch, &[LeasedBead], Timestamp),
        report: &mut JudgeReport,
    ) -> Result<Vec<LeasedBead>, EngineError> {
        // A bead handed out before was sorted then, or a call made for it
        // failed. Either way it is read now.
        let first: Vec<BeadId> = leased
            .iter()
            .filter(|bead| bead.attempts <= 1)
            .map(|bead| bead.bead_id)
            .collect();
        if first.is_empty() {
            return Ok(leased.to_vec());
        }
        let Some(transport) = transport else {
            report.triage_problem = Some("no_transport");
            return Ok(leased.to_vec());
        };
        let max_output_tokens = triage.binding.max_output_tokens;
        let now = self.clock.now().truncated_to_micros();
        let request = JudgePermitRequest {
            workspace: &batch.workspace,
            purpose: Purpose::Triage,
            new: &first,
            // The few beads nearest the new ones, so that a short reply is
            // read beside what it answers. No dispute is brought in: what
            // a bead says of an old one is the judge's to find.
            window: WindowOf::Near {
                within_ms: judge.settings.window_ms,
                max_beads: judge.settings.max_triage_context_beads,
                max_bytes: judge.settings.max_window_bytes,
                conflict_beads: 0,
            },
            destination: &triage.destination,
            reader: &triage.reader_ref,
            attempt: 1,
            repairs: None,
            sending: &|shown| {
                let request = render_triage(shown, max_output_tokens);
                let bytes = content_bytes(shown);
                (bytes > 0).then(|| Sending {
                    bytes,
                    reserved_tokens: u64::from(max_output_tokens)
                        + tokens_in((request.system.len() + request.user.len()) as u64),
                })
            },
            budget: triage.binding.budget,
            at: now,
        };
        let permit = asked_again(|| store.permit_judgment(&request))?;
        let (call_id, shown) = match permit {
            JudgePermit::Granted { call_id, shown, .. } => (call_id, shown),
            // No receipt was written and nothing is sent. The read that
            // follows is refused or permitted on its own terms, and
            // settles each bead.
            refused => {
                report.triage_problem = Some(match refused {
                    JudgePermit::OverBudget => "over_budget",
                    JudgePermit::NothingToCompare(_) => "nothing_to_compare",
                    JudgePermit::NothingToJudge(_) => "nothing_to_sort",
                    JudgePermit::Unsendable | JudgePermit::Granted { .. } => "nothing_to_show",
                });
                return Ok(leased.to_vec());
            }
        };
        let finish = |store: &mut dyn Store,
                      result: CallResult,
                      usage: Option<Usage>,
                      sorted: Option<&TriageWrite>| {
            let finish = TriageFinish {
                call_id,
                workspace: &batch.workspace,
                lease,
                result,
                usage,
                sorted,
                reader: &triage.reader_ref,
                at: self.clock.now().truncated_to_micros(),
            };
            // The store records the end of a call once, so a store that
            // is busy for a moment can be asked again.
            asked_again(|| store.finish_triage(&finish))
        };
        report.triage_calls += 1;
        let request = render_triage(&shown, max_output_tokens);
        let response = match transport.send(&triage.binding, &request) {
            Ok(response) => response,
            Err(e) => {
                let failed = failure(&e, 0);
                report.triage_problem = Some(failed.problem);
                finish(store, failed.result, None, None)?;
                return Ok(leased.to_vec());
            }
        };
        report.triage_input_tokens = response.usage.input_tokens;
        report.triage_output_tokens = response.usage.output_tokens;
        let sorted = match validate_triage(&response.text, &shown) {
            Ok(sorted) => TriageWrite {
                triage_rev: TRIAGE_REV,
                sorted: sorted.sorted,
                passed_over: sorted.passed_over,
            },
            Err(_) => {
                report.triage_problem = Some("reply_invalid");
                finish(store, CallResult::Rejected, Some(response.usage), None)?;
                return Ok(leased.to_vec());
            }
        };
        let finished = finish(
            store,
            CallResult::Accepted,
            Some(response.usage),
            Some(&sorted),
        )?;
        report.sorted = sorted.sorted.len() as u32;
        report.passed_over = finished.passed_over.len() as u32;
        Ok(leased
            .iter()
            .filter(|bead| !finished.passed_over.contains(&bead.bead_id))
            .copied()
            .collect())
    }

    fn read(
        &self,
        store: &mut dyn Store,
        transport: &dyn ModelTransport,
        reading: &Reading<'_>,
        report: &mut JudgeReport,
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
        let window = match reading.held {
            Some(_) => WindowOf::Held {
                about: &held_beads,
                later: settings.max_check_later_beads,
            },
            None => WindowOf::Near {
                within_ms: settings.window_ms,
                max_beads: settings.max_window_beads,
                max_bytes: settings.max_window_bytes,
                conflict_beads: settings.max_conflict_beads,
            },
        };

        // ---- first call ----
        let now = self.clock.now().truncated_to_micros();
        let request = JudgePermitRequest {
            workspace: &reading.batch.workspace,
            purpose: reading.purpose,
            new: &new,
            window,
            destination: &judge.destination,
            reader: &judge.reader_ref,
            attempt: 1,
            repairs: None,
            sending: &|shown| costs(&ask(shown), shown),
            budget: judge.binding.budget,
            at: now,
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
            refused => return self.put_off(store, reading, &refused, &new, false, report),
        };
        report.window_beads = shown.window.len() as u32;
        // New beads that may not be shown are settled with the first call.
        let mut aside: Vec<WorkUpdate> = not_shown
            .iter()
            .map(|(bead, reason)| {
                let (next, problem) = withheld(*reason, now);
                WorkUpdate {
                    item: reading.item(*bead),
                    next,
                    problem,
                }
            })
            .collect();
        let shown_new: Vec<BeadId> = shown.new.iter().map(|bead| bead.bead_id).collect();
        let shown_window: Vec<BeadId> = shown.window.iter().map(|bead| bead.bead_id).collect();

        let request = ask(&shown);
        let response = match transport.send(&judge.binding, &request) {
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
            workspace: &reading.batch.workspace,
            purpose: reading.purpose,
            new: &shown_new,
            // The same beads again, and no others.
            window: WindowOf::These(&shown_window),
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
            refused => return self.put_off(store, reading, &refused, &shown_new, true, report),
        };
        let response = match transport.send(&judge.binding, &repair_request) {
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
                    .map(|bead| WorkUpdate {
                        item: reading.item(*bead),
                        next: reading.retry(*bead, not_before, true),
                        problem: "reply_invalid",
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
        let id_key = &reading.batch.id_key;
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
                        hold: reading.judge.settings.second_read,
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
            .map(|bead| WorkUpdate {
                item: reading.item(*bead),
                next: if !failed.counts {
                    // Turned away before anything was read, for a reason
                    // that passes by itself: put off, its attempt given
                    // back.
                    WorkNext::Defer { not_before }
                } else if declined_alone {
                    WorkNext::Failed
                } else {
                    reading.retry(*bead, not_before, failed.alone)
                },
                problem: failed.problem,
            })
            .collect()
    }

    /// Settles the work of `beads`, for which a permit was refused.
    /// `called` says that a call was already made for them in this round,
    /// so that the attempt counts.
    fn put_off(
        &self,
        store: &mut dyn Store,
        reading: &Reading<'_>,
        refused: &JudgePermit,
        beads: &[BeadId],
        called: bool,
        report: &mut JudgeReport,
    ) -> Result<(), EngineError> {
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
        report.problem = settled
            .iter()
            .find(|(_, next, _)| *next == WorkNext::Done)
            .or(settled.first())
            .map(|(_, _, problem)| *problem);
        let work: Vec<WorkUpdate> = settled
            .into_iter()
            .map(|(bead, next, problem)| WorkUpdate {
                item: reading.item(bead),
                next: if called {
                    counted(
                        next,
                        reading.attempts(bead),
                        reading.judge.settings.max_attempts,
                    )
                } else {
                    next
                },
                problem,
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
            workspace: &reading.batch.workspace,
            lease: reading.lease,
            result: ended.result,
            usage: ended.usage,
            judgment: ended.judgment,
            settles: ended.settles,
            reader: &reading.judge.reader_ref,
            work: &ended.work,
            at,
            check_not_before: at.plus_millis(reading.judge.settings.check_after_ms),
        };
        // The store records the end of a call once, so a store that is
        // busy for a moment can be asked again.
        Ok(asked_again(|| store.finish_judgment(&finish))?)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::{Engine, EngineConfig, ManualClock};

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

    #[test]
    fn a_triage_is_a_second_binding_and_is_off_unless_one_is_named() {
        const QUICK: &str = r#"
[[binding]]
id = "quick"
provider = "stand-in"
endpoint = "https://Sorter.example.com/v1"
model = "stand-in-small"
max_output_tokens = 300
timeout_ms = 20000
"#;
        let plain = engine(r#"binding = "careful""#, QUICK).unwrap();
        let plain = plain.judge().unwrap();
        assert!(plain.triage.is_none());
        assert_eq!(plain.lease_ms(), 300_000);

        let sorted = engine("binding = \"careful\"\ntriage_binding = \"quick\"", QUICK).unwrap();
        let judge = sorted.judge().unwrap();
        let triage = judge.triage.as_ref().unwrap();
        // It sends text somewhere of its own, which a scope consents to.
        assert_eq!(triage.destination, "sorter.example.com");
        assert_eq!(
            (
                triage.reader_ref.binding_id.as_str(),
                triage.reader_ref.model.as_str(),
                triage.reader_ref.prompt_rev
            ),
            ("quick", "stand-in-small", crate::judge::TRIAGE_REV)
        );
        // A triage decides which beads a judge reads and nothing of how:
        // the judge is the same judge with one and without.
        assert_eq!(judge.reader_ref, plain.reader_ref);
        assert_ne!(triage.reader_ref.binding_rev, judge.reader_ref.binding_rev);
        // Its one call is made under the lease, which is longer by the
        // time that call may take.
        assert_eq!(judge.lease_ms(), 320_000);
        assert_eq!(judge.settings.max_triage_context_beads, 3);

        let refused = |judge: &str, binding: &str| engine(judge, binding).unwrap_err();
        assert!(
            refused("binding = \"careful\"\ntriage_binding = \"hasty\"", QUICK)
                .contains("judge.triage_binding `hasty` is not a configured [[binding]]")
        );
        let stray = refused(
            "binding = \"careful\"\ntriage_binding = \"password = hunter2\"",
            QUICK,
        );
        assert!(
            stray.contains("judge.triage_binding is not the id"),
            "{stray}"
        );
        assert!(!stray.contains("hunter2"), "{stray}");
        for setting in [
            "max_triage_context_beads = 0",
            "max_triage_context_beads = 17",
        ] {
            let said = refused(
                &format!("binding = \"careful\"\ntriage_binding = \"quick\"\n{setting}"),
                QUICK,
            );
            assert!(
                said.contains("judge.max_triage_context_beads must be 1 to 16"),
                "{setting}: {said}"
            );
        }
        // A triage's reply is limited as any reply is.
        assert!(
            refused(
                "binding = \"careful\"\ntriage_binding = \"quick\"",
                &QUICK.replace("max_output_tokens = 300", "max_output_tokens = 0")
            )
            .contains("binding `quick`: max_output_tokens must be 1 or more")
        );
    }
}
