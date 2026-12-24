//! `sync --mirror`: makes every other profile that holds chats hold exactly the destination's.
//! A chat the destination lacks is removed from them (tombstoned, metadata moved to the trash
//! folder), including one that was never copied into the destination. A tombstone for a chat the
//! destination has is lifted, or the app would not show the copy. Profiles with no chats stay
//! empty.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::time::SystemTime;

use serde_json::Value;

use crate::cli::SyncArgs;
use crate::commands::transfer::app_running;
use crate::error::{Error, Result};
use crate::store::{Profile, Session, Store, copy_atomic, unix_ms};
use crate::{obj, output};

pub fn run(store: &Store, dest: &Profile, args: &SyncArgs) -> Result<()> {
    let mut wanted: BTreeMap<String, Session> = dest.sessions()?.into_iter().map(|s| (s.id.clone(), s)).collect();
    if wanted.is_empty() {
        return Err(Error::invalid(format!("{} has no chats; mirroring it would remove every chat.", dest.id()))
            .fix("claude-sessions list"));
    }

    let others: Vec<Profile> = store.profiles()?.into_iter().filter(|p| p.id() != dest.id()).collect();
    let mut targets = Vec::new();
    for profile in &others {
        let sessions = profile.sessions()?;
        if !sessions.is_empty() {
            targets.push((profile, sessions));
        }
    }

    // First bring the destination's own chats up to date, so mirroring never loses newer work.
    let mut newer: BTreeMap<&str, (&Profile, &Session)> = BTreeMap::new();
    for (profile, sessions) in &targets {
        for session in sessions {
            let Some(here) = wanted.get(&session.id) else { continue };
            let best = newer.get(session.id.as_str()).map_or(here.last_activity, |(_, s)| s.last_activity);
            if session.last_activity > best {
                newer.insert(&session.id, (profile, session));
            }
        }
    }
    let mut updated = Vec::new();
    let mut replacements = Vec::new();
    for (id, (_, session)) in &newer {
        let here = &wanted[*id];
        if !args.dry_run {
            copy_atomic(&session.path, &here.path)?;
        }
        updated.push(session.to_json(dest));
        // Every profile gets this copy from here on.
        let source = if args.dry_run { &session.path } else { &here.path };
        let replacement = Session {
            id: (*id).to_string(),
            path: source.clone(),
            title: session.title.clone(),
            cwd: session.cwd.clone(),
            archived: here.archived || session.archived,
            last_activity: session.last_activity,
            worktree_gone: session.worktree_gone,
        };
        replacements.push(replacement);
    }
    wanted.extend(replacements.into_iter().map(|s| (s.id.clone(), s)));

    let trash = store.trash_dir();
    let now = unix_ms(SystemTime::now());
    let (mut removed, mut transferred, mut restored) = (Vec::new(), Vec::new(), Vec::new());
    // A deletion recorded anywhere, even in an empty profile, would undo the mirror on the next sync.
    for profile in &others {
        for id in profile.deleted_ids().into_iter().filter(|id| wanted.contains_key(id)).collect::<HashSet<_>>() {
            if !args.dry_run {
                profile.lift_tombstone(&id, &trash)?;
            }
            restored.push(obj! { "id" => id, "profile" => profile.id() });
        }
    }

    for (profile, sessions) in &targets {
        for session in sessions.iter().filter(|s| !wanted.contains_key(&s.id)) {
            if !args.dry_run {
                profile.add_tombstone(&session.id, now)?;
                profile.trash(session, &trash)?;
            }
            removed.push(session.to_json(profile));
        }

        let mut archived = Vec::new();
        for (id, source) in wanted.iter().filter(|(_, s)| !s.worktree_gone) {
            let present = sessions.iter().find(|s| &s.id == id);
            let same = present
                .is_some_and(|p| matches!((fs::read(&p.path), fs::read(&source.path)), (Ok(a), Ok(b)) if a == b));
            if same {
                continue;
            }
            if !args.dry_run {
                copy_atomic(&source.path, &profile.dir.join(format!("{id}.json")))?;
            }
            if source.archived {
                archived.push(id.clone());
            }
            let row = source.to_json(profile);
            if present.is_some() {
                updated.push(row);
            } else {
                transferred.push(row);
            }
        }
        if !args.dry_run && !archived.is_empty() {
            profile.add_archived(&archived)?;
        }
    }

    let changed = !(removed.is_empty() && transferred.is_empty() && updated.is_empty() && restored.is_empty());
    let next = if args.dry_run {
        "Dry run: nothing was written."
    } else if changed {
        "Quit the Claude app completely and reopen it; it reads the session list only at startup."
    } else {
        "Already in sync."
    };
    let kept_in = (!args.dry_run && !(removed.is_empty() && restored.is_empty())).then(|| trash.display().to_string());
    let mut result = obj! {
        "status" => "ok",
        "dryRun" => args.dry_run,
        "mirrored" => dest.id(),
        "removed" => Value::Array(removed),
        "trash" => kept_in,
        "transferred" => Value::Array(transferred),
        "updated" => Value::Array(updated),
        "restored" => Value::Array(restored),
        "next" => next,
    };
    if let Some(running) = app_running() {
        result["appRunning"] = running.into();
    }
    output::write(&result);
    Ok(())
}
