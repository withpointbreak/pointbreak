//! A single historical NTFS interval. Only clear, postflight-checked steps are resumable.
use std::cell::Cell;
use std::rc::Rc;

use super::{
    DEFAULT_MAX_BYTES, DEFAULT_MAX_RECORDS, JOURNAL_READ_BUFFER_BYTES, JournalNativeCursor,
    read_i64, read_u64, take_record, validate_continuity, validate_record_name,
};
use crate::error::{Result, ShoreError};

const PAGES_PER_STEP: u64 = 16;
const MAX_STEPS: u64 = 4;

pub(crate) trait JournalPageSource {
    fn head(&self) -> Result<(JournalNativeCursor, i64)>;
    fn read_page(&mut self, start: i64, journal_id: u64) -> Result<&[u8]>;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ScanWork {
    pub(crate) pages: u64,
    pub(crate) bytes: u64,
    pub(crate) records: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Step {
    More { next_usn: i64 },
    Changed,
    Complete(JournalNativeCursor),
}

pub(crate) struct FixedTargetReader<S> {
    source: S,
    origin: JournalNativeCursor,
    target: JournalNativeCursor,
    last_head: i64,
    next_usn: i64,
    bytes_limit: u64,
    records_limit: u64,
    steps: u64,
    work: ScanWork,
    resumable: bool,
    // Interior pages already proved for this ordinary one-step suffix.
    interior: PageStart,
    last_page: Option<PageStart>,
}

impl<S: JournalPageSource> FixedTargetReader<S> {
    pub(super) fn begin(
        source: S,
        origin: &JournalNativeCursor,
        bytes: u64,
        records: u64,
    ) -> Result<Self> {
        let (target, floor) = source.head()?;
        check_head(origin, &target, floor, origin.next_usn)?;
        Ok(Self {
            source,
            origin: origin.clone(),
            last_head: target.next_usn,
            target,
            next_usn: origin.next_usn,
            bytes_limit: bytes.min(MAX_STEPS * DEFAULT_MAX_BYTES),
            records_limit: records.min(MAX_STEPS * DEFAULT_MAX_RECORDS),
            steps: 0,
            work: ScanWork::default(),
            resumable: true,
            interior: PageStart::default(),
            last_page: None,
        })
    }

    #[cfg(any(windows, test))]
    pub(super) fn suffix(
        source: S,
        interval: &VerifiedInterval,
        bytes: u64,
        records: u64,
    ) -> Result<Self> {
        let mut reader = Self::begin(source, &interval.origin, bytes, records)?;
        if reader.last_head < interval.last_head.get() {
            return Err(ShoreError::Message(
                "regressing NTFS journal head after verified interval".into(),
            ));
        }
        interval.last_head.set(reader.last_head);
        let suffix = interval.suffix.get();
        reader.interior = suffix.tail;
        reader.next_usn = if reader.target.next_usn == suffix.verified_end {
            suffix.verified_end
        } else {
            suffix.tail.usn
        };
        Ok(reader)
    }

    #[cfg(windows)]
    pub(super) fn sampled_head(&self) -> &JournalNativeCursor {
        &self.target
    }

    pub(crate) fn work(&self) -> ScanWork {
        self.work
    }

    fn validate_head(&mut self, covered_end: i64) -> Result<()> {
        let (head, floor) = self.source.head()?;
        check_head(&self.origin, &head, floor, self.last_head.max(covered_end))?;
        self.last_head = head.next_usn;
        Ok(())
    }

    /// Check cancellation/deadline before and after I/O. Any failure, including a
    /// failed postflight, closes this reader. Work attempted remains observable.
    pub(crate) fn read_step(&mut self, mut checkpoint: impl FnMut() -> Result<()>) -> Result<Step> {
        if !std::mem::take(&mut self.resumable) {
            return Err(ShoreError::Message(
                "NTFS fixed-target reader is closed".into(),
            ));
        }
        checkpoint()?;
        self.validate_head(self.next_usn)?;
        self.steps += 1;
        let before = self.work;
        let mut next = self.next_usn;
        let mut changed = false;
        let mut page_end = next;
        let page_limit = PAGES_PER_STEP - self.interior.pages;
        let record_limit = before.records + (DEFAULT_MAX_RECORDS - self.interior.records);
        while next < self.target.next_usn && self.work.pages - before.pages < page_limit {
            if !self.can_read_page() {
                return Err(self.work_cap());
            }
            checkpoint()?;
            self.last_page = Some(PageStart {
                usn: next,
                pages: self.interior.pages + self.work.pages - before.pages,
                records: self.interior.records + self.work.records - before.records,
            });
            self.work.pages += 1;
            let bytes = self.source.read_page(next, self.origin.journal_id)?;
            self.work.bytes += bytes.len() as u64;
            (page_end, changed) = inspect_page(
                bytes,
                next,
                &self.target,
                &mut self.work.records,
                self.records_limit.min(record_limit),
            )?;
            if changed {
                break;
            }
            next = page_end.min(self.target.next_usn);
        }
        checkpoint()?;
        self.validate_head(page_end)?;
        checkpoint()?;
        if changed {
            return Ok(Step::Changed);
        }
        if next == self.target.next_usn {
            return Ok(Step::Complete(self.target.clone()));
        }
        if self.steps == MAX_STEPS || !self.can_read_page() {
            return Err(self.work_cap());
        }
        self.next_usn = next;
        self.resumable = true;
        Ok(Step::More { next_usn: next })
    }

    fn work_cap(&self) -> ShoreError {
        ShoreError::Message(format!(
            "NTFS fixed-target journal work cap was exhausted (steps={}, bytes={}/{}, records={}/{}, pages={})",
            self.steps,
            self.work.bytes,
            self.bytes_limit,
            self.work.records,
            self.records_limit,
            self.work.pages,
        ))
    }

    fn can_read_page(&self) -> bool {
        self.bytes_limit - self.work.bytes >= JOURNAL_READ_BUFFER_BYTES as u64
            && self.work.records < self.records_limit
    }
}

fn inspect_page(
    bytes: &[u8],
    start: i64,
    target: &JournalNativeCursor,
    examined: &mut u64,
    limit: u64,
) -> Result<(i64, bool)> {
    if bytes.len() > JOURNAL_READ_BUFFER_BYTES {
        return Err(ShoreError::Message("oversized NTFS journal page".into()));
    }
    let end = read_i64(bytes, 0).map_err(ShoreError::Message)?;
    if end <= start {
        return Err(ShoreError::Message(
            "NTFS journal cursor did not advance".into(),
        ));
    }
    let mut records = &bytes[8..];
    let mut previous = None;
    let mut changed = false;
    while !records.is_empty() {
        if *examined >= limit {
            return Err(ShoreError::Message(format!(
                "NTFS fixed-target journal work cap was exhausted (records={examined}/{limit})"
            )));
        }
        *examined += 1;
        let record = take_record(&mut records).map_err(ShoreError::Message)?;
        let usn = read_i64(record, 24).map_err(ShoreError::Message)?;
        if usn < start || usn >= end || previous.is_some_and(|last| usn <= last) {
            return Err(ShoreError::Message(
                "NTFS journal record outside page order".into(),
            ));
        }
        previous = Some(usn);
        validate_record_name(record).map_err(ShoreError::Message)?;
        changed |= usn < target.next_usn
            && read_u64(record, 16).map_err(ShoreError::Message)?
                == target.directory_file_reference;
    }
    Ok((end, changed))
}

fn check_head(
    origin: &JournalNativeCursor,
    head: &JournalNativeCursor,
    floor: i64,
    last: i64,
) -> Result<()> {
    validate_continuity(origin, head, floor)
        .map_err(|why| ShoreError::Message(why.mechanism().into()))?;
    if origin.next_usn < 0 || floor < 0 || head.next_usn < last {
        return Err(ShoreError::Message(
            "invalid or regressing NTFS journal head".into(),
        ));
    }
    Ok(())
}

/// Private to the live reader process. The retained floor must still cover
/// the original anchor on every suffix read, including an empty suffix.
pub(crate) struct VerifiedInterval {
    pub(super) origin: JournalNativeCursor,
    pub(super) endpoint: JournalNativeCursor,
    last_head: Rc<Cell<i64>>,
    suffix: Cell<RequestSuffix>,
}

#[derive(Clone, Copy, Default)]
struct PageStart {
    usn: i64,
    pages: u64,
    records: u64,
}

#[derive(Clone, Copy)]
struct RequestSuffix {
    verified_end: i64,
    tail: PageStart,
}

impl RequestSuffix {
    fn empty(endpoint: i64) -> Self {
        Self {
            verified_end: endpoint,
            tail: PageStart {
                usn: endpoint,
                ..Default::default()
            },
        }
    }
}

impl VerifiedInterval {
    /// Start from the published endpoint on every operation. Retain the highest
    /// observed head so a rollback between requests is still detectable.
    pub(crate) fn for_request(&self) -> Self {
        Self {
            origin: self.origin.clone(),
            endpoint: self.endpoint.clone(),
            last_head: Rc::clone(&self.last_head),
            suffix: Cell::new(RequestSuffix::empty(self.endpoint.next_usn)),
        }
    }
}

pub(crate) trait JournalBudget {
    fn remaining(&self) -> Result<(u64, u64)>;
    fn checkpoint(&self) -> Result<()>;
    fn account(&self, bytes: u64, records: u64) -> Result<()>;
}

impl<S: JournalPageSource> FixedTargetReader<S> {
    pub(super) fn metered_step(&mut self, budget: &impl JournalBudget) -> Result<Step> {
        let before = self.work;
        let result = self.read_step(|| budget.checkpoint());
        budget.account(
            self.work.bytes - before.bytes,
            self.work.records - before.records,
        )?;
        result
    }

    pub(super) fn prove(mut self, budget: &impl JournalBudget) -> Result<VerifiedInterval> {
        loop {
            let start = self.next_usn;
            let outcome = self.metered_step(budget)?;
            eprintln!(
                "NTFS recovery step {} start={} target={} result={outcome:?} cumulative={:?}",
                self.steps, start, self.target.next_usn, self.work
            );
            match outcome {
                Step::More { .. } => continue,
                Step::Changed => {
                    return Err(ShoreError::Message(
                        "NTFS recovery found an event-directory change".into(),
                    ));
                }
                Step::Complete(endpoint) => {
                    return Ok(VerifiedInterval {
                        origin: self.origin,
                        suffix: Cell::new(RequestSuffix::empty(endpoint.next_usn)),
                        endpoint,
                        last_head: Rc::new(Cell::new(self.last_head)),
                    });
                }
            }
        }
    }

    pub(super) fn check_suffix(
        &mut self,
        interval: &VerifiedInterval,
        budget: &impl JournalBudget,
    ) -> Result<Step> {
        let result = self.metered_step(budget);
        interval
            .last_head
            .set(interval.last_head.get().max(self.last_head));
        // A moved head may extend the final (partly filled) page. Reread
        // that page, charging actual work, and count all earlier pages
        // against the original one-step limit. A failed check adds no coverage.
        if let Ok(Step::Complete(end)) = &result
            && let Some(tail) = self.last_page
        {
            interval.suffix.set(RequestSuffix {
                verified_end: end.next_usn,
                tail,
            });
        }
        result
    }
}
