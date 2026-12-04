use std::cell::Cell;
use std::rc::Rc;

use super::fixed_target::{
    FixedTargetReader, JournalBudget, JournalPageSource, Step, VerifiedInterval,
};
use super::tests::{cursor, page, record};
use super::{JOURNAL_READ_BUFFER_BYTES, JournalNativeCursor};
use crate::error::{Result, ShoreError};

struct Pages {
    current: JournalNativeCursor,
    head_updates: Vec<(usize, JournalNativeCursor, i64)>,
    reads: Rc<Cell<usize>>,
    first_page: Option<Vec<u8>>,
    requests: Vec<i64>,
    bytes: Vec<u8>,
    change_at: Option<i64>,
}

impl Pages {
    fn new(target: i64) -> Self {
        Self {
            current: cursor(11, target),
            head_updates: Vec::new(),
            reads: Rc::default(),
            first_page: None,
            requests: Vec::new(),
            bytes: Vec::new(),
            change_at: None,
        }
    }
}

impl JournalPageSource for &mut Pages {
    fn head(&self) -> Result<(JournalNativeCursor, i64)> {
        let head = self
            .head_updates
            .iter()
            .rev()
            .find(|(after_pages, _, _)| self.requests.len() >= *after_pages);
        Ok(
            head.map_or((self.current.clone(), 0), |(_, cursor, floor)| {
                (cursor.clone(), *floor)
            }),
        )
    }

    fn read_page(&mut self, start: i64, journal_id: u64) -> Result<&[u8]> {
        assert_eq!(journal_id, self.current.journal_id);
        self.requests.push(start);
        self.reads.set(self.requests.len());
        let end = (start + 10).min(self.head()?.0.next_usn);
        self.bytes = self.first_page.take().unwrap_or_else(|| {
            let mut records = vec![record(
                2,
                if self.change_at == Some(start) {
                    41
                } else {
                    40
                },
                start,
                "",
            )];
            if let Some(usn) = self.change_at.filter(|usn| start < *usn && *usn < end) {
                records.push(record(2, 41, usn, ""));
            }
            page(end, &records)
        });
        Ok(&self.bytes)
    }
}

#[test]
fn resumes_at_the_kernel_cursor_and_keeps_the_original_target() {
    let mut pages = Pages::new(181);
    pages.head_updates.push((16, cursor(11, 5000), 0));
    let mut reader =
        FixedTargetReader::begin(&mut pages, &cursor(11, 7), u64::MAX, u64::MAX).unwrap();
    assert_eq!(
        reader.read_step(|| Ok(())).unwrap(),
        Step::More { next_usn: 167 }
    );
    assert_eq!(reader.work().pages, 16);
    assert_eq!(
        reader.read_step(|| Ok(())).unwrap(),
        Step::Complete(cursor(11, 181))
    );
    assert_eq!(reader.work().records, 18);
    assert_eq!(reader.work().bytes, 18 * 72);
    assert_eq!(pages.requests, (7..181).step_by(10).collect::<Vec<_>>());
}

#[test]
fn change_at_step_boundary_refuses_and_change_at_target_belongs_to_suffix() {
    let mut pages = Pages::new(181);
    pages.change_at = Some(167);
    let mut reader =
        FixedTargetReader::begin(&mut pages, &cursor(11, 7), u64::MAX, u64::MAX).unwrap();
    assert_eq!(
        reader.read_step(|| Ok(())).unwrap(),
        Step::More { next_usn: 167 }
    );
    assert_eq!(reader.read_step(|| Ok(())).unwrap(), Step::Changed);
    assert!(reader.read_step(|| Ok(())).is_err());

    // The last native page spans [167,177). The event at 171 belongs to
    // the next scan even though its record was physically present in this one.
    let mut pages = Pages::new(171);
    pages.change_at = Some(171);
    pages.head_updates.push((16, cursor(11, 187), 0));
    let mut reader =
        FixedTargetReader::begin(&mut pages, &cursor(11, 7), u64::MAX, u64::MAX).unwrap();
    assert_eq!(
        reader.read_step(|| Ok(())).unwrap(),
        Step::More { next_usn: 167 }
    );
    let Step::Complete(endpoint) = reader.read_step(|| Ok(())).unwrap() else {
        panic!("prefix did not complete");
    };
    assert_eq!(endpoint, cursor(11, 171));
    assert_eq!(reader.work().records, 18);
    let mut suffix = FixedTargetReader::begin(&mut pages, &endpoint, u64::MAX, u64::MAX).unwrap();
    assert_eq!(suffix.read_step(|| Ok(())).unwrap(), Step::Changed);
}

#[test]
fn cancellation_after_a_native_read_prevents_completion_and_resume() {
    for (target, cancel_after) in [(17, 0), (17, 1), (27, 1)] {
        let mut pages = Pages::new(target);
        let reads = Rc::clone(&pages.reads);
        let mut reader =
            FixedTargetReader::begin(&mut pages, &cursor(11, 7), u64::MAX, u64::MAX).unwrap();
        let error = reader
            .read_step(|| {
                if reads.get() >= cancel_after {
                    return Err(ShoreError::Message("cancelled".into()));
                }
                Ok(())
            })
            .unwrap_err();
        assert!(error.to_string().contains("cancelled"));
        assert_eq!(reader.work().pages, cancel_after as u64);
        assert!(reader.read_step(|| Ok(())).is_err());
        assert_eq!(pages.requests.len(), cancel_after);
    }
}

#[test]
fn budget_exhaustion_is_terminal_and_does_not_issue_a_sixty_fifth_read() {
    let mut pages = Pages::new(648);
    let mut reader =
        FixedTargetReader::begin(&mut pages, &cursor(11, 7), u64::MAX, u64::MAX).unwrap();
    for next_usn in [167, 327, 487] {
        assert_eq!(
            reader.read_step(|| Ok(())).unwrap(),
            Step::More { next_usn }
        );
    }
    let error = reader.read_step(|| Ok(())).unwrap_err();
    assert!(error.to_string().contains("work cap"));
    assert!(reader.read_step(|| Ok(())).is_err());
    assert_eq!(reader.work().pages, 64);
    assert!(reader.work().bytes <= 64 * JOURNAL_READ_BUFFER_BYTES as u64);
    assert_eq!(pages.requests.len(), 64);
}

#[test]
fn refuses_lost_original_floor_changed_identity_and_head_rollback_after_read() {
    let mut other_directory = cursor(11, 300);
    other_directory.directory_file_reference += 1;
    for (head, floor) in [
        (cursor(11, 300), 8),
        (cursor(12, 300), 0),
        (other_directory, 0),
        (cursor(11, 250), 0),
    ] {
        let mut pages = Pages::new(181);
        pages.head_updates = vec![(16, cursor(11, 300), 0), (17, head, floor)];
        let mut reader =
            FixedTargetReader::begin(&mut pages, &cursor(11, 7), u64::MAX, u64::MAX).unwrap();
        assert_eq!(
            reader.read_step(|| Ok(())).unwrap(),
            Step::More { next_usn: 167 }
        );
        assert!(reader.read_step(|| Ok(())).is_err());
        assert!(reader.read_step(|| Ok(())).is_err());
    }
}

#[test]
fn malformed_or_uncovered_page_never_returns_a_verified_cursor() {
    for invalid in [
        vec![0; 7],
        page(7, &[]),
        page(18, &[]),
        page(17, &[record(2, 40, 8, ""), record(2, 41, 7, "")]),
        page(17, &[record(2, 40, 6, "")]),
        page(17, &[record(2, 40, 17, "")]),
        page(17, &[record(3, 41, 7, "")]),
    ] {
        let mut pages = Pages::new(17);
        pages.first_page = Some(invalid);
        let mut reader =
            FixedTargetReader::begin(&mut pages, &cursor(11, 7), u64::MAX, u64::MAX).unwrap();
        assert!(reader.read_step(|| Ok(())).is_err());
        assert_eq!(reader.work().pages, 1);
        assert!(reader.read_step(|| Ok(())).is_err());
    }
}

#[test]
fn final_allowed_page_can_complete_or_detect_a_transient_child() {
    for change_at in [None, Some(7), Some(646)] {
        let mut pages = Pages::new(647);
        pages.change_at = change_at;
        let mut reader =
            FixedTargetReader::begin(&mut pages, &cursor(11, 7), u64::MAX, u64::MAX).unwrap();
        let mut outcome = reader.read_step(|| Ok(())).unwrap();
        while matches!(outcome, Step::More { .. }) {
            outcome = reader.read_step(|| Ok(())).unwrap();
        }
        assert_eq!(
            outcome,
            if change_at.is_some() {
                Step::Changed
            } else {
                Step::Complete(cursor(11, 647))
            }
        );
        assert_eq!(
            reader.work().pages,
            if change_at == Some(7) { 1 } else { 64 }
        );
        assert!(reader.read_step(|| Ok(())).is_err());
    }
}

#[test]
fn lower_limits_reserve_each_read_and_keep_partial_work_on_refusal() {
    let page_size = JOURNAL_READ_BUFFER_BYTES as u64;
    for (bytes, records, expected_reads, examined) in [
        (page_size - 1, 10, 0, 0),
        (2 * page_size, 0, 0, 0),
        (page_size, 10, 1, 2),
        (2 * page_size, 1, 1, 1),
    ] {
        let mut pages = Pages::new(27);
        // Two unrelated records in the first page.
        pages.first_page = Some(page(17, &[record(2, 40, 7, ""), record(2, 40, 11, "")]));
        let mut reader =
            FixedTargetReader::begin(&mut pages, &cursor(11, 7), bytes, records).unwrap();
        assert!(
            reader
                .read_step(|| Ok(()))
                .unwrap_err()
                .to_string()
                .contains("work cap")
        );
        assert_eq!(reader.work().pages, expected_reads);
        assert_eq!(reader.work().records, examined);
        assert!(reader.read_step(|| Ok(())).is_err());
    }
    let mut pages = Pages::new(7);
    let mut empty = FixedTargetReader::begin(&mut pages, &cursor(11, 7), 0, 0).unwrap();
    assert_eq!(
        empty.read_step(|| Ok(())).unwrap(),
        Step::Complete(cursor(11, 7))
    );
    assert_eq!(empty.work().pages, 0);
}

#[cfg(windows)]
#[test]
fn retained_handle_separates_the_verified_prefix_from_a_transient_event_suffix() {
    use std::fs::{self, OpenOptions};
    use std::os::windows::fs::OpenOptionsExt;

    use super::RetainedJournal;
    let root = tempfile::tempdir().unwrap();
    let events = root.path().join("events");
    fs::create_dir(&events).unwrap();
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(0x0200_0000)
        .open(&events)
        .unwrap();
    let journal = RetainedJournal::capture(&events, &directory).unwrap();
    let stamp = journal.stamp();
    let origin = stamp.native_cursor().unwrap();
    fs::write(root.path().join("unrelated"), b"outside events").unwrap();
    let mut prefix = journal
        .fixed_target(&directory, origin, u64::MAX, u64::MAX)
        .unwrap();
    let transient = events.join("transient");
    fs::write(&transient, b"direct child").unwrap();
    fs::remove_file(transient).unwrap();
    let endpoint = loop {
        let result = prefix.read_step(|| Ok(())).unwrap();
        println!(
            "prefix from {}: {result:?}, cumulative work {:?}",
            origin.next_usn,
            prefix.work()
        );
        match result {
            Step::More { .. } => continue,
            Step::Changed => panic!("prefix included the later event"),
            Step::Complete(endpoint) => break endpoint,
        }
    };
    assert!(endpoint.next_usn > origin.next_usn);
    assert!(prefix.work().pages > 0 && prefix.work().records > 0);
    let mut suffix = journal
        .fixed_target(&directory, &endpoint, u64::MAX, u64::MAX)
        .unwrap();
    loop {
        let result = suffix.read_step(|| Ok(())).unwrap();
        println!(
            "suffix from {}: {result:?}, cumulative work {:?}",
            endpoint.next_usn,
            suffix.work()
        );
        match result {
            Step::More { .. } => continue,
            Step::Changed => break,
            Step::Complete(_) => panic!("suffix missed the transient event"),
        }
    }
    assert!(suffix.work().records > 0);
}

#[derive(Default)]
struct Charges {
    records: Cell<u64>,
    limit: Option<u64>,
    cancelled: Cell<bool>,
}
impl JournalBudget for Charges {
    fn remaining(&self) -> Result<(u64, u64)> {
        Ok((
            u64::MAX,
            self.limit.unwrap_or(u64::MAX) - self.records.get(),
        ))
    }
    fn checkpoint(&self) -> Result<()> {
        if self.cancelled.get() {
            return Err(ShoreError::Message("cancelled".into()));
        }
        Ok(())
    }
    fn account(&self, _: u64, records: u64) -> Result<()> {
        self.records.set(self.records.get() + records);
        Ok(())
    }
}

#[test]
fn recovered_suffix_keeps_original_retention_and_checks_work_on_failure() {
    let budget = Charges::default();
    let mut pages = Pages::new(181);
    let prefix = FixedTargetReader::begin(&mut pages, &cursor(11, 7), u64::MAX, u64::MAX)
        .unwrap()
        .prove(&budget)
        .unwrap();
    assert_eq!(budget.records.get(), 18);
    let mut suffix = Pages::new(192);
    let mut reader = FixedTargetReader::suffix(&mut suffix, &prefix, u64::MAX, u64::MAX).unwrap();
    assert_eq!(
        reader.check_suffix(&prefix, &budget).unwrap(),
        Step::Complete(cursor(11, 192))
    );
    assert_eq!(suffix.requests, [181, 191]);
    assert_eq!(budget.records.get(), 20);
    for (head, floor) in [(191, 0), (193, 8)] {
        let mut bad = Pages::new(head);
        bad.head_updates.push((0, cursor(11, head), floor));
        assert!(FixedTargetReader::suffix(&mut bad, &prefix, u64::MAX, u64::MAX).is_err());
        assert!(bad.requests.is_empty());
    }
    let mut invalid = Pages::new(193);
    invalid.first_page = Some(page(193, &[record(3, 40, 191, "")]));
    let mut reader = FixedTargetReader::suffix(&mut invalid, &prefix, u64::MAX, u64::MAX).unwrap();
    assert!(reader.check_suffix(&prefix, &budget).is_err());
    assert_eq!(budget.records.get(), 21);
}

#[test]
fn repeated_checks_share_only_the_request_prefix_and_keep_the_original_step_limit() {
    let budget = Charges::default();
    let mut pages = Pages::new(7);
    let published = FixedTargetReader::begin(&mut pages, &cursor(11, 7), u64::MAX, u64::MAX)
        .unwrap()
        .prove(&budget)
        .unwrap();
    let request = published.for_request();
    let check = |pages: &mut Pages, proof: &VerifiedInterval| {
        let mut reader = FixedTargetReader::suffix(pages, proof, u64::MAX, u64::MAX)?;
        reader.check_suffix(proof, &budget)
    };
    let mut first = Pages::new(162);
    assert_eq!(
        check(&mut first, &request).unwrap(),
        Step::Complete(cursor(11, 162))
    );
    assert_eq!(first.requests.len(), 16);

    let mut stable = Pages::new(162);
    assert_eq!(
        check(&mut stable, &request).unwrap(),
        Step::Complete(cursor(11, 162))
    );
    assert!(stable.requests.is_empty());
    budget.cancelled.set(true);
    assert!(
        check(&mut stable, &request)
            .unwrap_err()
            .to_string()
            .contains("cancelled")
    );
    budget.cancelled.set(false);
    stable.head_updates.push((0, cursor(11, 162), 8));
    assert!(check(&mut stable, &request).is_err());

    // A new request has to read all 16 pages again, even at the same head.
    let mut fresh = Pages::new(162);
    assert_eq!(
        check(&mut fresh, &published.for_request()).unwrap(),
        Step::Complete(cursor(11, 162))
    );
    assert_eq!(first.requests, fresh.requests);
    assert!(check(&mut Pages::new(161), &published.for_request()).is_err());
    let mut boundary = Pages::new(167);
    boundary.change_at = Some(162);
    assert_eq!(check(&mut boundary, &request).unwrap(), Step::Changed);
    assert_eq!(boundary.requests, [157]);
    let mut changed_again = Pages::new(168);
    changed_again.change_at = Some(162);
    assert_eq!(check(&mut changed_again, &request).unwrap(), Step::Changed);

    // A seventeenth page still requires explicit recovery, including on retry.
    for _ in 0..2 {
        let mut large = Pages::new(168);
        assert_eq!(
            check(&mut large, &request).unwrap(),
            Step::More { next_usn: 167 }
        );
        assert_eq!(large.requests, [157]);
    }
}

#[test]
fn exact_request_rechecks_a_growing_2622_record_suffix_within_the_visit_budget() {
    struct Packed {
        head: i64,
        bytes: Vec<u8>,
    }
    impl JournalPageSource for &mut Packed {
        fn head(&self) -> Result<(JournalNativeCursor, i64)> {
            Ok((cursor(11, self.head), 0))
        }
        fn read_page(&mut self, start: i64, _: u64) -> Result<&[u8]> {
            let end = (start + 1023).min(self.head);
            let records: Vec<_> = (start..end).map(|usn| record(2, 40, usn, "")).collect();
            self.bytes = page(end, &records);
            Ok(&self.bytes)
        }
    }
    let budget = Charges {
        limit: Some(100_000),
        ..Default::default()
    };
    let mut pages = Packed {
        head: 7,
        bytes: Vec::new(),
    };
    let published = FixedTargetReader::begin(&mut pages, &cursor(11, 7), u64::MAX, u64::MAX)
        .unwrap()
        .prove(&budget)
        .unwrap();
    let request = published.for_request();
    for extra in 0..64 {
        pages.head = 7 + 2622 + extra;
        let head = pages.head;
        let (bytes, records) = budget.remaining().unwrap();
        let mut reader = FixedTargetReader::suffix(&mut pages, &request, bytes, records).unwrap();
        assert_eq!(
            reader.check_suffix(&request, &budget).unwrap(),
            Step::Complete(cursor(11, head))
        );
        assert_eq!(reader.work().pages, if extra == 0 { 3 } else { 1 });
    }
    assert_eq!(budget.records.get(), 2622 + (577..=639).sum::<u64>());

    // Reopening at the published endpoint for every gate exhausts the same
    // budget even if the volume stops growing.
    let cold = Charges {
        limit: Some(100_000),
        ..Default::default()
    };
    for _ in 0..37 {
        let (bytes, records) = cold.remaining().unwrap();
        let fresh = published.for_request();
        let mut reader = FixedTargetReader::suffix(&mut pages, &fresh, bytes, records).unwrap();
        assert!(matches!(
            reader.check_suffix(&fresh, &cold).unwrap(),
            Step::Complete(_)
        ));
    }
    let (bytes, records) = cold.remaining().unwrap();
    let fresh = published.for_request();
    let mut reader = FixedTargetReader::suffix(&mut pages, &fresh, bytes, records).unwrap();
    assert!(
        reader
            .check_suffix(&fresh, &cold)
            .unwrap_err()
            .to_string()
            .contains("work cap")
    );
    assert_eq!(cold.records.get(), 100_000);
}
