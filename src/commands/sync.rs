//! `transfer`, preceded by carrying deletions across profiles. A tombstone only counts in the
//! profile that holds it, so a chat deleted in one comes back from another's copy, and a new
//! profile has no tombstones at all. Here a tombstone in any profile counts in every profile,
//! unless some copy was used after the deletion. Removed metadata files are moved to a trash
//! folder, not erased; transcripts are never touched.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::cli::{SyncArgs, TransferArgs};
use crate::commands::mirror;
use crate::commands::transfer::{single, transfer};
use crate::error::Result;
use crate::store::{Profile, Session, Store};
use crate::{obj, output};

pub fn run(args: &SyncArgs) -> Result<()> {
    let store = Store::open()?;
    let dest = match &args.to {
        Some(spec) => single(store.resolve(spec)?, spec)?,
        None => store.current()?,
    };

    if args.mirror {
        return mirror::run(&store, &dest, args);
    }

    let profiles = store.profiles()?;
    let mut deleted_at: HashMap<String, i64> = HashMap::new();
    let mut copies: Vec<(&Profile, Session)> = Vec::new();
    for profile in &profiles {
        for (id, at) in profile.tombstones()? {
            let latest = deleted_at.entry(id).or_insert(at);
            *latest = (*latest).max(at);
        }
        copies.extend(profile.sessions()?.into_iter().map(|s| (profile, s)));
    }

    // Used after it was deleted means someone brought it back on purpose.
    let revived: HashSet<&str> = copies
        .iter()
        .filter(|(_, s)| deleted_at.get(&s.id).is_some_and(|&at| s.last_activity.is_some_and(|used| used > at)))
        .map(|(_, s)| s.id.as_str())
        .collect();
    let gone: HashSet<String> = deleted_at.keys().filter(|id| !revived.contains(id.as_str())).cloned().collect();

    let trash = store.trash_dir();
    let mut removed = Vec::new();
    for (profile, session) in copies.iter().filter(|(_, s)| gone.contains(&s.id)) {
        if !args.dry_run {
            // Tombstone first: an interrupted run must not lose the record of the deletion.
            profile.add_tombstone(&session.id, deleted_at[&session.id])?;
            profile.trash(session, &trash)?;
        }
        removed.push(session.to_json(profile));
    }

    let copy = TransferArgs {
        from: Vec::new(),
        to: Some(dest.id()),
        sessions: Vec::new(),
        skip_archived: false,
        dry_run: args.dry_run,
    };
    // One profile has nothing to copy from.
    let copied = if profiles.len() > 1 { Some(transfer(&store, &copy, &gone)?) } else { None };
    let list = |key: &str| copied.as_ref().map_or_else(|| Value::Array(Vec::new()), |c| c[key].clone());
    let (transferred, updated) = (list("transferred"), list("updated"));
    let changed = !removed.is_empty() || [&transferred, &updated].iter().any(|v| *v != &Value::Array(Vec::new()));

    let next = if args.dry_run {
        "Dry run: nothing was written."
    } else if changed {
        "Quit the Claude app completely and reopen it; it reads the session list only at startup."
    } else {
        "Already in sync."
    };
    let kept_in = (!args.dry_run && !removed.is_empty()).then(|| trash.display().to_string());
    let mut result = obj! {
        "status" => "ok",
        "dryRun" => args.dry_run,
        "to" => dest.id(),
        "removed" => Value::Array(removed),
        "trash" => kept_in,
        "transferred" => transferred,
        "updated" => updated,
        "next" => next,
    };
    if let Some(running) = copied.as_ref().and_then(|c| c.get("appRunning")) {
        result["appRunning"] = running.clone();
    }
    output::write(&result);
    Ok(())
}
