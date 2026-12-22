//! Roll back the exact keys touched by a previous selection. A backup is
//! only a source for those values and never replaces an entire document.
//! The old destination must still be valid and gets its own fresh review.

use super::*;
use crate::setup_cmd::{
    journal::{Journal, Phase},
    local::read,
};

const UNAVAILABLE: &str =
    "Passender Auswahlbeleg oder unveränderte Sicherung fehlt. Auswahl erneut lokal prüfen.";

fn source(site: &Site, args: &PlanArgs) -> Result<Review, String> {
    let source =
        Journal::read(site, args.source_receipt.ok_or(UNAVAILABLE)?)?.ok_or(UNAVAILABLE)?;
    if source.phase != Phase::Verified
        || source.review.satisfied
        || !matches!(
            (source.review.goal, source.evidence),
            (Goal::SelectModel, Evidence::ProfileModelSelected)
                | (Goal::SelectUia, Evidence::ProfileUiaSelected)
        )
    {
        return Err(UNAVAILABLE.into());
    }
    Ok(source.review)
}

fn selected(config: &ResolvedConfig, goal: Goal) -> Result<Option<PlanArgs>, String> {
    let settings = &config.harness;
    let mut args = PlanArgs {
        goal,
        provider: None,
        model: None,
        definition: None,
        device: None,
        instance: None,
        source_receipt: None,
        expect_proposal: None,
    };
    match goal {
        Goal::SelectModel => {
            if settings.default_provider.is_none() && settings.default_model.is_none() {
                return Ok(None);
            }
            args.provider.clone_from(&settings.default_provider);
            args.model.clone_from(&settings.default_model);
        }
        Goal::SelectUia => {
            if settings.active_uia_definition.is_none() {
                return Ok(None);
            }
            args.definition.clone_from(&settings.active_uia_definition);
        }
        _ => return Err(UNAVAILABLE.into()),
    }
    args.validate()?;
    Ok(Some(args))
}

fn observed(
    site: &Site,
    root: &File,
    document: &str,
    goal: Goal,
) -> Result<(ContentDigest, Value), String> {
    let config = site.resolve(document)?;
    ConfigAgents::from_config_validated(&config).map_err(|_| INVALID)?;
    let (destination, preview) = if let Some(args) = selected(&config, goal)? {
        let target = endpoint(&config, &args)?;
        (Some(target.fingerprint), target.preview)
    } else {
        (
            None,
            json!({"operation":"clear_explicit_selection","activation":"next_start",
            "next_start_may_require_setup":true}),
        )
    };
    let snapshot = digest(&(
        "harw.setup.restore/v1",
        site.revision(root, document)?,
        goal,
        destination,
    ))?;
    Ok((snapshot, preview))
}

struct Undo {
    change: Change,
    values: Vec<(&'static str, Option<String>)>,
}

fn undo(site: &Site, root: &File, args: &PlanArgs) -> Result<Undo, String> {
    let original = source(site, args)?;
    let current = site.document(root)?;
    let config = site.resolve(&current)?;
    let request = selected(&config, original.goal)?.ok_or(CHANGED)?;
    if digest(&request)? != original.request {
        return Err(CHANGED.into());
    }
    super::verified(site, root, &request, &original)?;
    let active = endpoint(&config, &request)?;
    let dir = site.profile_dir(root)?;
    check_files(&dir)?;
    let mut backups = read_dir_names(dir.as_fd())
        .map_err(|_| STORAGE)?
        .into_iter()
        .filter_map(|s| s.into_string().ok())
        .filter(|name| {
            name.strip_prefix("config.toml.bak.")
                .is_some_and(|s| s.parse::<u32>().is_ok())
        })
        .collect::<Vec<_>>();
    if backups.len() > 5 {
        return Err(UNAVAILABLE.into());
    }
    backups.sort();
    let mut matching = None;
    for name in backups {
        let raw = read(&dir, &name, 1024 * 1024)?;
        if fingerprint(site, root, &raw, &active)? == original.before {
            matching = Some(raw);
            break;
        }
    }
    let old: toml_edit::DocumentMut = matching.ok_or(UNAVAILABLE)?.parse().map_err(|_| INVALID)?;
    let mut candidate: toml_edit::DocumentMut = current.parse().map_err(|_| INVALID)?;
    let mut values = Vec::new();
    for (field, _) in fields(&request)? {
        let prior = old
            .get(field)
            .map(|item| item.as_str().ok_or(INVALID))
            .transpose()?;
        match prior {
            Some(value) => {
                let item = candidate.get_mut(field).ok_or(CHANGED)?;
                let decor = item.as_value().ok_or(INVALID)?.decor().clone();
                *item = toml_edit::value(value);
                *item.as_value_mut().ok_or(INVALID)?.decor_mut() = decor;
            }
            None => {
                candidate.remove(field);
            }
        }
        values.push((field, prior.map(str::to_owned)));
    }
    let rendered = Zeroizing::new(candidate.to_string());
    let (after, preview) = observed(site, root, &rendered, original.goal)?;
    let before = digest(&(original.id()?, original.before, original.after, after))?;
    Ok(Undo {
        values,
        change: Change {
            before,
            after: Some(after),
            satisfied: false,
            preview: json!({"operation":"restore_profile_selection","source_receipt":original.id()?,
                "from":active.preview,"to":preview,"restores_other_keys":false,
                "restores_credentials":false,"restores_grants":false,"network":false}),
        },
    })
}

pub(in crate::setup_cmd) fn prepare(
    site: &Site,
    root: &File,
    args: &PlanArgs,
) -> Result<Change, String> {
    Ok(undo(site, root, args)?.change)
}

pub(in crate::setup_cmd) fn verified(
    site: &Site,
    root: &File,
    args: &PlanArgs,
    review: &Review,
) -> Result<Evidence, String> {
    site.fence(review.root.ok_or(CHANGED)?)?;
    let goal = source(site, args)?.goal;
    let live = observed(site, root, &site.document(root)?, goal)?.0;
    if Some(live) != review.after {
        return Err(CHANGED.into());
    }
    Ok(Evidence::SelectionRestored)
}

pub(in crate::setup_cmd) fn apply(
    site: &Site,
    root: &File,
    args: &PlanArgs,
    review: &Review,
    deadline: i64,
) -> Result<Evidence, String> {
    exact(site, args, review, deadline)?;
    let mut writer =
        ConfigWriter::open_locked(&site.profile.join("config.toml")).map_err(|_| STORAGE)?;
    let restoration = undo(site, root, args)?;
    if restoration.change.before != review.before || writer.document() != *site.document(root)? {
        return Err(CHANGED.into());
    }
    for (key, value) in restoration.values {
        if let Some(value) = value {
            writer
                .set_value(key, toml_edit::value(value))
                .map_err(|_| INVALID)?;
        } else if !writer.remove_value(key) {
            return Err(CHANGED.into());
        }
    }
    let rendered = Zeroizing::new(writer.document());
    let after = observed(site, root, &rendered, source(site, args)?.goal)?.0;
    if Some(after) != review.after {
        return Err(CHANGED.into());
    }
    exact(site, args, review, deadline)?;
    match writer.save_with_outcome().map_err(|_| CHANGED)? {
        ConfigSaveOutcome::Committed => verified(site, root, args, review),
        ConfigSaveOutcome::DurabilityUncertain(_) => Err(STORAGE.into()),
    }
}
