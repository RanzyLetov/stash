use crate::backend::{BackendError, ClipboardEvent, ClipboardWatch};
use crate::ingest::{IngestOutcome, ingest_offer};
use redb::Database;
use std::path::Path;

/// Runs the watch loop until the backend is cancelled or fails.
///
/// The backend is responsible for producing events and stopping; the core
/// applies ingest policy and reports outcomes through `on_outcome`.
pub fn watch_events(
    watch: &mut dyn ClipboardWatch,
    db: &Database,
    images_dir: &Path,
    mut on_outcome: impl FnMut(&IngestOutcome),
) -> Result<(), BackendError> {
    while let Some(event) = watch.next_event()? {
        match event {
            ClipboardEvent::Changed(mut offer) => {
                let outcome = ingest_offer(db, images_dir, offer.as_mut());
                on_outcome(&outcome);
            }
            ClipboardEvent::Cleared => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{
        BackendError, CancelToken, ClipboardEvent, ClipboardFormat, ClipboardOffer, ClipboardWatch,
        TextFormat,
    };
    use crate::store;
    use std::collections::VecDeque;
    use std::io::{Cursor, Read};
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct NoopCancel;
    impl CancelToken for NoopCancel {
        fn cancel(&self) {}
    }

    struct FakeOffer {
        data: Vec<u8>,
    }

    impl ClipboardOffer for FakeOffer {
        fn formats(&self) -> Vec<ClipboardFormat> {
            vec![ClipboardFormat::Text(TextFormat::Plain)]
        }

        fn receive(
            &mut self,
            _format: ClipboardFormat,
        ) -> Result<Box<dyn Read + '_>, BackendError> {
            Ok(Box::new(Cursor::new(self.data.clone())))
        }
    }

    struct FakeWatch {
        events: VecDeque<Vec<u8>>,
    }

    impl ClipboardWatch for FakeWatch {
        fn next_event(&mut self) -> Result<Option<ClipboardEvent<'_>>, BackendError> {
            match self.events.pop_front() {
                Some(data) => Ok(Some(ClipboardEvent::Changed(Box::new(FakeOffer { data })))),
                None => Ok(None),
            }
        }

        fn cancel_token(&self) -> Arc<dyn CancelToken> {
            Arc::new(NoopCancel)
        }
    }

    #[test]
    fn watch_loop_ingests_events_and_reports_outcomes() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("stash-watch-{}-{nanos}", std::process::id()));
        let db_path = base.join("clipboard.redb");
        let images_dir = base.join("images");
        let db = store::open_db(&db_path).unwrap();

        let mut watch = FakeWatch {
            events: VecDeque::from(vec![
                b"first".to_vec(),
                b"second".to_vec(),
                b"second".to_vec(),
            ]),
        };
        let mut outcomes = Vec::new();
        watch_events(&mut watch, &db, &images_dir, |outcome| {
            outcomes.push(outcome.clone());
        })
        .unwrap();

        assert_eq!(
            outcomes,
            vec![
                IngestOutcome::SavedText { bytes: 5 },
                IngestOutcome::SavedText { bytes: 6 },
                IngestOutcome::Duplicate,
            ]
        );
        let _ = std::fs::remove_dir_all(base);
    }
}
