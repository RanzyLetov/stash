use stash_core::Paths;
use stash_core::backend::{CancelToken, ClipboardBackend};
use stash_core::ingest::{IngestOutcome, SkipReason};
use stash_core::{store as db, watch};
use std::error::Error;
use std::sync::Arc;

/// Platform services supplied by the binary that links the shared CLI.
pub trait Platform {
    fn paths(&self) -> Paths;
    fn backend(&self) -> Box<dyn ClipboardBackend>;
    fn install_signal_cancel(&self, token: Arc<dyn CancelToken>) -> Result<(), Box<dyn Error>>;
}

pub enum Command {
    Watch,
    List {
        filter: db::KindFilter,
    },
    Get {
        start: usize,
        end: usize,
        filter: db::KindFilter,
    },
    GetById {
        id: u64,
    },
    Delete {
        id: u64,
    },
    Clear,
    Help,
}

pub fn parse(args: &[String]) -> Result<Command, Box<dyn Error>> {
    const LIST_USAGE: &str = "usage: stash --list [--kind <text|files|images>]";
    const GET_USAGE: &str = "usage: stash --get <start> <end> [--kind <text|files|images>]";

    match args {
        [] => Ok(Command::Help),
        [flag] if flag == "--daemon" => Ok(Command::Watch),
        [flag, ..] if flag == "--daemon" => Err("usage: stash --daemon".into()),
        [flag, rest @ ..] if flag == "--list" => {
            let filter = parse_kind_option(rest, LIST_USAGE)?;
            Ok(Command::List { filter })
        }
        [flag, start, end, rest @ ..] if flag == "--get" => {
            let start = parse_index("start", start)?;
            let end = parse_index("end", end)?;
            if start >= end {
                return Err(format!(
                    "invalid --get range {start} {end}: start must be less than end"
                )
                .into());
            }
            let filter = parse_kind_option(rest, GET_USAGE)?;
            Ok(Command::Get { start, end, filter })
        }
        [flag, ..] if flag == "--get" => Err(GET_USAGE.into()),
        [flag, id] if flag == "--get-id" => Ok(Command::GetById { id: parse_id(id)? }),
        [flag, ..] if flag == "--get-id" => Err("usage: stash --get-id <id>".into()),
        [flag, id] if flag == "--delete" => Ok(Command::Delete { id: parse_id(id)? }),
        [flag, ..] if flag == "--delete" => Err("usage: stash --delete <id>".into()),
        [flag] if flag == "--clear" => Ok(Command::Clear),
        [flag] if flag == "--help" || flag == "-h" => Ok(Command::Help),
        [flag, ..] => Err(format!("unknown argument '{flag}'\n{}", usage()).into()),
    }
}

fn parse_kind_option(args: &[String], usage_line: &str) -> Result<db::KindFilter, Box<dyn Error>> {
    match args {
        [] => Ok(db::KindFilter::ALL),
        [flag, value] if flag == "--kind" => {
            let filter = db::KindFilter::parse(value)
                .map_err(|message| format!("{message}\n{usage_line}"))?;
            Ok(filter)
        }
        _ => Err(usage_line.to_string().into()),
    }
}

pub fn run(command: Command, platform: &dyn Platform) -> Result<(), Box<dyn Error>> {
    match command {
        Command::Watch => {
            let paths = platform.paths();
            let db = db::open_db(&paths.db)?;

            let cleanup = db::cleanup_entries(&db)?;
            if cleanup.total_removed() > 0 {
                println!(
                    "Database cleanup: removed {} expired, {} over the limit ({} entries), {} over the image quota",
                    cleanup.expired_removed,
                    cleanup.overflow_removed,
                    db::MAX_ENTRIES,
                    cleanup.quota_removed
                );
            }

            let orphan_images = db::cleanup_orphan_images(&db, &paths.images_dir)?;
            if orphan_images > 0 {
                println!("Removed {orphan_images} orphaned image file(s)");
            }

            let backend = platform.backend();
            let mut session = backend.start()?;
            platform.install_signal_cancel(session.cancel_token())?;
            println!(
                "Watching the {}... Press Ctrl+C to stop. Database: {}",
                backend.name(),
                paths.db.display()
            );
            watch::watch_events(session.as_mut(), &db, &paths.images_dir, print_outcome)?;
            println!("Watcher stopped.");
        }
        Command::List { filter } => {
            let path = platform.paths().db;
            if let Some(db) = db::open_db_read_only(&path)? {
                let count = db::get_all_entries(&db, filter)?;
                if count == 0 {
                    if filter.is_all() {
                        eprintln!("No entries yet (database: {})", path.display());
                    } else {
                        eprintln!("No matching entries (database: {})", path.display());
                    }
                }
            } else {
                eprintln!("Database has not been created yet: {}", path.display());
            }
        }
        Command::Get { start, end, filter } => {
            let path = platform.paths().db;
            if let Some(db) = db::open_db_read_only(&path)? {
                db::get_entries_range(&db, start, end, filter)?;
            } else {
                eprintln!("Database has not been created yet: {}", path.display());
            }
        }
        Command::GetById { id } => {
            let path = platform.paths().db;
            if let Some(db) = db::open_db_read_only(&path)? {
                if !db::get_entry_by_id(&db, id)? {
                    eprintln!("Entry id={id} not found");
                }
            } else {
                eprintln!("Database has not been created yet: {}", path.display());
            }
        }
        Command::Delete { id } => {
            let path = platform.paths().db;
            if !path.exists() {
                eprintln!("Database has not been created yet: {}", path.display());
                return Ok(());
            }
            let db = db::open_db(&path)?;
            if db::delete_entry(&db, id)? {
                println!("Deleted entry id={id}");
            } else {
                eprintln!("Entry id={id} not found");
            }
        }
        Command::Clear => {
            let path = platform.paths().db;
            if !path.exists() {
                eprintln!("Database has not been created yet: {}", path.display());
                return Ok(());
            }
            let db = db::open_db(&path)?;
            let removed = db::clear_entries(&db)?;
            println!("Removed entries: {removed}");
        }
        Command::Help => println!("{}", usage()),
    }

    Ok(())
}

fn print_outcome(outcome: &IngestOutcome) {
    match outcome {
        IngestOutcome::SavedText { bytes } => println!("Saved text entry ({bytes} bytes)"),
        IngestOutcome::SavedFiles { files } => {
            println!("Saved file list entry ({files} file(s))");
        }
        IngestOutcome::SavedImage { bytes } => println!("Saved image entry ({bytes} bytes)"),
        IngestOutcome::Duplicate | IngestOutcome::Ignored => {}
        IngestOutcome::Skipped(SkipReason::EntryTooLarge { limit }) => {
            eprintln!("Skipped clipboard entry: exceeds maximum size of {limit} bytes");
        }
        IngestOutcome::Skipped(SkipReason::ImageTooLarge { limit }) => {
            eprintln!("Skipped image entry: exceeds maximum size of {limit} bytes");
        }
        IngestOutcome::Skipped(SkipReason::InvalidImage { format }) => {
            eprintln!(
                "Skipped image entry: payload does not match '{}'",
                format.mime()
            );
        }
        IngestOutcome::Failed(message) => eprintln!("{message}"),
    }
}

fn usage() -> &'static str {
    "Usage:\n  \
     stash --daemon              watch the clipboard and save text, files, and images\n  \
     stash --list [--kind <text|files|images>]                list saved entries\n  \
     stash --get <start> <end> [--kind <text|files|images>]   print entries with indices in [start, end)\n  \
     stash --get-id <id>         print the entry with the given id\n  \
     stash --delete <id>         delete an entry by id\n  \
     stash --clear               delete all entries"
}

fn parse_index(name: &str, value: &str) -> Result<usize, Box<dyn Error>> {
    value.parse::<usize>().map_err(|_| {
        format!("invalid {name} value for --get: '{value}' (expected an integer >= 0)").into()
    })
}

fn parse_id(value: &str) -> Result<u64, Box<dyn Error>> {
    value
        .parse::<u64>()
        .map_err(|_| format!("invalid id value: '{value}' (expected an unsigned integer)").into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn daemon_requires_explicit_flag() {
        assert!(matches!(parse(&args(&[])).unwrap(), Command::Help));
        assert!(matches!(
            parse(&args(&["--daemon"])).unwrap(),
            Command::Watch
        ));
        assert!(parse(&args(&["--daemon", "extra"])).is_err());
    }

    #[test]
    fn parses_list_and_get_kind_filters() {
        match parse(&args(&["--list"])).unwrap() {
            Command::List { filter } => assert!(filter.is_all()),
            _ => panic!("expected list command"),
        }
        match parse(&args(&["--list", "--kind", "text"])).unwrap() {
            Command::List { filter } => {
                assert_eq!(filter, db::KindFilter::parse("text").unwrap());
            }
            _ => panic!("expected list command"),
        }
        match parse(&args(&["--get", "10", "20", "--kind", "files,images"])).unwrap() {
            Command::Get { start, end, filter } => {
                assert_eq!((start, end), (10, 20));
                assert_eq!(filter, db::KindFilter::parse("files,images").unwrap());
            }
            _ => panic!("expected get command"),
        }
    }

    #[test]
    fn rejects_invalid_kind_filters_and_positions() {
        assert!(parse(&args(&["--list", "--kind", "video"])).is_err());
        assert!(parse(&args(&["--list", "--kind"])).is_err());
        assert!(parse(&args(&["--list", "--kind", "text", "extra"])).is_err());
        assert!(parse(&args(&["--get", "0", "10", "--kind", ""])).is_err());
        assert!(parse(&args(&["--get", "0", "10", "--kind"])).is_err());
        assert!(parse(&args(&["--get", "--kind", "text"])).is_err());
    }
}
