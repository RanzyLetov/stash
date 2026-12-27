use crate::{db, wayland};
use std::error::Error;

pub enum Command {
    Watch,
    List,
    Get { start: usize, end: usize },
    Delete { id: u16 },
    Clear,
    Help,
}

pub fn parse(args: &[String]) -> Result<Command, Box<dyn Error>> {
    match args {
        // No flags — run the background clipboard watcher.
        [] => Ok(Command::Watch),
        [flag] if flag == "--list" => Ok(Command::List),
        [flag, start, end] if flag == "--get" => {
            let start = parse_index("start", start)?;
            let end = parse_index("end", end)?;
            if start >= end {
                return Err(format!(
                    "invalid --get range {start} {end}: start must be less than end"
                )
                .into());
            }
            Ok(Command::Get { start, end })
        }
        [flag, ..] if flag == "--get" => Err("usage: stash --get <start> <end>".into()),
        [flag, id] if flag == "--delete" => Ok(Command::Delete { id: parse_id(id)? }),
        [flag, ..] if flag == "--delete" => Err("usage: stash --delete <id>".into()),
        [flag] if flag == "--clear" => Ok(Command::Clear),
        [flag] if flag == "--help" || flag == "-h" => Ok(Command::Help),
        [flag, ..] => Err(format!("unknown argument '{flag}'\n{}", usage()).into()),
    }
}

pub fn run(command: Command) -> Result<(), Box<dyn Error>> {
    match command {
        Command::Watch => {
            let path = db::db_path();
            let db = db::open_db(&path)?;

            let cleanup = db::cleanup_entries(&db)?;
            if cleanup.total_removed() > 0 {
                println!(
                    "Database cleanup: removed {} expired, {} over the limit ({} entries)",
                    cleanup.expired_removed,
                    cleanup.overflow_removed,
                    db::MAX_ENTRIES
                );
            }

            wayland::watch_clipboard(&db, &path)?;
        }
        Command::List => {
            let path = db::db_path();
            if let Some(db) = db::open_db_read_only(&path)? {
                let count = db::get_all_entries(&db)?;
                if count == 0 {
                    eprintln!("No entries yet (database: {})", path.display());
                }
            } else {
                eprintln!("Database has not been created yet: {}", path.display());
            }
        }
        Command::Get { start, end } => {
            let path = db::db_path();
            if let Some(db) = db::open_db_read_only(&path)? {
                db::get_entries_range(&db, start, end)?;
            } else {
                eprintln!("Database has not been created yet: {}", path.display());
            }
        }
        Command::Delete { id } => {
            let path = db::db_path();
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
            let path = db::db_path();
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

fn usage() -> &'static str {
    "Usage:\n  \
     stash                       watch the Wayland clipboard and save text\n  \
     stash --list                list all saved entries\n  \
     stash --get <start> <end>   print entries with indices in [start, end)\n  \
     stash --delete <id>         delete an entry by id\n  \
     stash --clear               delete all entries"
}

fn parse_index(name: &str, value: &str) -> Result<usize, Box<dyn Error>> {
    value.parse::<usize>().map_err(|_| {
        format!("invalid {name} value for --get: '{value}' (expected an integer >= 0)").into()
    })
}

fn parse_id(value: &str) -> Result<u16, Box<dyn Error>> {
    value
        .parse::<u16>()
        .map_err(|_| format!("invalid id value: '{value}' (expected an integer 0..=65535)").into())
}
