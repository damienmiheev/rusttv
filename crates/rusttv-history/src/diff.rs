//! What changed between two snapshots, as data: the TV and the CLI turn it
//! into words in their own language (HISTORY.md § 2).

use std::collections::BTreeSet;

use crate::state::{Launcher, PackageState, SETTING_KEYS, State};

/// Built-in tiles every Home has (RustTV Remote; History's panel tile,
/// PANELS.md § 6), which a change list names only as moved.
const EVERY_HOME: [&str; 2] = ["remote", "panel:history"];

/// One difference between two snapshots.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Change {
    /// The tile order changed, on Home or in a folder (tiles that moved,
    /// in their new order).
    Reordered {
        /// Tiles whose position changed.
        moved: Vec<String>,
    },
    /// A tile appeared on Home (an app was installed, or a built-in tile
    /// came with an update).
    Added {
        /// The tile's name.
        tile: String,
    },
    /// A tile left Home (an app was removed); a tile hidden is only
    /// [`Change::Hidden`].
    Removed {
        /// The tile's name.
        tile: String,
    },
    /// A folder was made.
    FolderAdded {
        /// Its tile name (`folder:<number>`).
        folder: String,
        /// Its name.
        name: String,
    },
    /// A folder went (its last tile left it).
    FolderRemoved {
        /// Its tile name.
        folder: String,
        /// Its name.
        name: String,
    },
    /// A folder got a new name.
    FolderRenamed {
        /// Its tile name.
        folder: String,
        /// Before.
        old: String,
        /// After.
        new: String,
    },
    /// An app or a built-in tile went into a folder or came out of one.
    InFolder {
        /// The tile's name (an app's component, or `about`, `panel:history`).
        tile: String,
        /// The folder's tile name.
        folder: String,
        /// The folder's name.
        name: String,
        /// Whether the tile is in the folder now.
        inside: bool,
    },
    /// An app or a built-in tile was hidden or shown again.
    Hidden {
        /// The tile's name (an app's component, or `about`, `panel:history`).
        tile: String,
        /// Whether it is hidden now.
        hidden: bool,
    },
    /// A phone was paired with RustTV Remote.
    PhonePaired {
        /// Its id (32 hex digits).
        id: String,
        /// Its name.
        name: String,
    },
    /// A paired phone was removed.
    PhoneRemoved {
        /// Its id.
        id: String,
        /// Its name.
        name: String,
    },
    /// The update switch changed.
    UpdateCheck {
        /// Its new value.
        on: bool,
    },
    /// The effects switch changed.
    Effects {
        /// Its new value: fewer effects.
        reduced: bool,
    },
    /// The idle screen switch changed (PANELS.md § 9 Q6).
    Ambient {
        /// Its new value: Home dims to a clock after a while.
        on: bool,
    },
    /// The safe look turned on or off (PANEL_STUDIO.md § 10.4).
    SafeLook {
        /// Its new value: the emergency Home shows in place of Home.
        on: bool,
    },
    /// The chosen theme changed (`None` = default look).
    ActiveTheme {
        /// The newly chosen theme's package id, or `None` for the default.
        id: Option<String>,
    },
    /// Whether `runtime: code` theme packages are allowed (PANEL_STUDIO.md § 5.9).
    AllowCodeThemes {
        /// Its new value.
        on: bool,
    },
    /// A global setting changed; `None` = unset.
    Setting {
        /// The key.
        key: String,
        /// Before.
        old: Option<String>,
        /// After.
        new: Option<String>,
    },
    /// A package's state changed, or it appeared or disappeared from what the
    /// Mac observed; `None` = not observed.
    Package {
        /// The package name.
        name: String,
        /// Before.
        old: Option<PackageState>,
        /// After.
        new: Option<PackageState>,
    },
    /// A theme package was installed, updated or is gone (format 10).
    Theme {
        /// Its id.
        id: String,
        /// The version before, if it was installed.
        old: Option<String>,
        /// The version after, if it is installed.
        new: Option<String>,
    },
    /// The firmware fingerprint changed.
    Firmware {
        /// Before.
        old: Option<String>,
        /// After.
        new: Option<String>,
    },
    /// A Home takeover started or ended.
    Takeover {
        /// Whether it is active now.
        active: bool,
    },
}

/// What changed from `old` to `new`, in a fixed order: launcher, settings,
/// packages, device. Animation scales compare as numbers, unset = "1".
pub fn diff(old: &State, new: &State) -> Vec<Change> {
    let mut changes = Vec::new();
    let (was, now) = (&old.launcher, &new.launcher);

    let mut moved = moved_tiles(&was.order, &now.order);
    for (folder, then) in &now.folders {
        if let Some(before) = was.folders.get(folder) {
            moved.extend(moved_tiles(&before.apps, &then.apps));
        }
    }
    if !moved.is_empty() {
        changes.push(Change::Reordered { moved });
    }
    // Apps and built-in tiles on Home, in folders or not; folders aren't tiles here.
    let on_home = |launcher: &Launcher| -> Vec<String> {
        launcher
            .order
            .iter()
            .filter(|tile| !launcher.folders.contains_key(*tile))
            .chain(launcher.folders.values().flat_map(|folder| &folder.apps))
            .cloned()
            .collect()
    };
    let (before, after) = (on_home(was), on_home(now));
    // Every Home has these tiles; snapshots before they were recorded
    // (format 5, format 6) left them out, so they only seem to come or go
    // (only their moves count).
    let shown = |tile: &&String| !EVERY_HOME.contains(&tile.as_str());
    // A tile hidden, or shown again, is only `hidden` (below), not removed
    // or added too.
    for tile in after
        .iter()
        .filter(shown)
        .filter(|tile| !before.contains(tile) && !was.hidden.contains(*tile))
    {
        changes.push(Change::Added { tile: tile.clone() });
    }
    for tile in before
        .iter()
        .filter(shown)
        .filter(|tile| !after.contains(tile) && !now.hidden.contains(*tile))
    {
        changes.push(Change::Removed { tile: tile.clone() });
    }
    for (folder, then) in &now.folders {
        if !was.folders.contains_key(folder) {
            changes.push(Change::FolderAdded {
                folder: folder.clone(),
                name: then.name.clone(),
            });
        }
    }
    let folder_of = |launcher: &Launcher, tile: &String| {
        launcher
            .folders
            .iter()
            .find(|(_, folder)| folder.apps.contains(tile))
            .map(|(id, folder)| (id.clone(), folder.name.clone()))
    };
    for tile in after.iter().filter(|tile| before.contains(tile)) {
        let (from, to) = (folder_of(was, tile), folder_of(now, tile));
        if from.as_ref().map(|(id, _)| id) == to.as_ref().map(|(id, _)| id) {
            continue;
        }
        if let Some((folder, name)) = from {
            changes.push(Change::InFolder {
                tile: tile.clone(),
                folder,
                name,
                inside: false,
            });
        }
        if let Some((folder, name)) = to {
            changes.push(Change::InFolder {
                tile: tile.clone(),
                folder,
                name,
                inside: true,
            });
        }
    }
    for (folder, then) in &now.folders {
        if let Some(before) = was.folders.get(folder)
            && before.name != then.name
        {
            changes.push(Change::FolderRenamed {
                folder: folder.clone(),
                old: before.name.clone(),
                new: then.name.clone(),
            });
        }
    }
    for (folder, before) in &was.folders {
        if !now.folders.contains_key(folder) {
            changes.push(Change::FolderRemoved {
                folder: folder.clone(),
                name: before.name.clone(),
            });
        }
    }
    let hidden: BTreeSet<&String> = old
        .launcher
        .hidden
        .symmetric_difference(&new.launcher.hidden)
        .collect();
    for tile in hidden {
        changes.push(Change::Hidden {
            tile: tile.clone(),
            hidden: new.launcher.hidden.contains(tile),
        });
    }
    for (id, name) in &now.phones {
        if !was.phones.contains_key(id) {
            changes.push(Change::PhonePaired {
                id: id.clone(),
                name: name.clone(),
            });
        }
    }
    for (id, name) in &was.phones {
        if !now.phones.contains_key(id) {
            changes.push(Change::PhoneRemoved {
                id: id.clone(),
                name: name.clone(),
            });
        }
    }
    if old.launcher.update_check != new.launcher.update_check {
        changes.push(Change::UpdateCheck {
            on: new.launcher.update_check,
        });
    }
    if old.launcher.reduced_effects != new.launcher.reduced_effects {
        changes.push(Change::Effects {
            reduced: new.launcher.reduced_effects,
        });
    }
    if old.launcher.ambient_off != new.launcher.ambient_off {
        changes.push(Change::Ambient {
            on: !new.launcher.ambient_off,
        });
    }
    if old.launcher.safe_look != new.launcher.safe_look {
        changes.push(Change::SafeLook {
            on: new.launcher.safe_look,
        });
    }
    if old.launcher.active_theme != new.launcher.active_theme {
        changes.push(Change::ActiveTheme {
            id: new.launcher.active_theme.clone(),
        });
    }
    if old.launcher.allow_code_themes != new.launcher.allow_code_themes {
        changes.push(Change::AllowCodeThemes {
            on: new.launcher.allow_code_themes,
        });
    }

    for key in SETTING_KEYS {
        if old.setting(key) != new.setting(key) {
            changes.push(Change::Setting {
                key: key.to_owned(),
                old: old.settings.global.get(key).cloned(),
                new: new.settings.global.get(key).cloned(),
            });
        }
    }

    let names: BTreeSet<&String> = old.packages.keys().chain(new.packages.keys()).collect();
    for name in names {
        let (was, now) = (old.packages.get(name), new.packages.get(name));
        if was != now {
            changes.push(Change::Package {
                name: name.clone(),
                old: was.copied(),
                new: now.copied(),
            });
        }
    }

    let ids: BTreeSet<&String> = old.themes.keys().chain(new.themes.keys()).collect();
    for id in ids {
        let (was, now) = (old.themes.get(id), new.themes.get(id));
        if was != now {
            changes.push(Change::Theme {
                id: id.clone(),
                old: was.map(|theme| theme.version.clone()),
                new: now.map(|theme| theme.version.clone()),
            });
        }
    }

    if old.device.fingerprint != new.device.fingerprint {
        changes.push(Change::Firmware {
            old: old.device.fingerprint.clone(),
            new: new.device.fingerprint.clone(),
        });
    }
    if old.device.takeover != new.device.takeover {
        changes.push(Change::Takeover {
            active: new.device.takeover == Some(true),
        });
    }
    changes
}

/// Tiles in both lists whose place among the tiles they share changed, in
/// their new order.
fn moved_tiles(old: &[String], new: &[String]) -> Vec<String> {
    let common = new.iter().filter(|tile| old.contains(tile));
    let before = old.iter().filter(|tile| new.contains(tile));
    common
        .zip(before)
        .filter(|(now, was)| now != was)
        .map(|(now, _)| now.clone())
        .collect()
}

/// A one-line English summary, for `git log` on the Mac (HISTORY.md § 2).
/// People see words made from the [`Change`]s in their own language instead.
pub(crate) fn summary(changes: &[Change]) -> String {
    let Some(first) = changes.first() else {
        return "No change".to_owned();
    };
    let one = match first {
        Change::Reordered { .. } => "Reordered apps".to_owned(),
        Change::Added { tile } => format!("Added {}", tile.split('/').next().unwrap_or(tile)),
        Change::Removed { tile } => format!("Removed {}", tile.split('/').next().unwrap_or(tile)),
        Change::Hidden { tile, hidden } => {
            let app = tile.split('/').next().unwrap_or(tile);
            format!("{} {app}", if *hidden { "Hid" } else { "Showed" })
        }
        Change::FolderAdded { name, .. } => format!("Made folder {name}"),
        Change::FolderRemoved { name, .. } => format!("Removed folder {name}"),
        Change::FolderRenamed { old, new, .. } => format!("Renamed folder {old} to {new}"),
        Change::InFolder {
            tile, name, inside, ..
        } => {
            let app = tile.split('/').next().unwrap_or(tile);
            if *inside {
                format!("Put {app} in {name}")
            } else {
                format!("Took {app} out of {name}")
            }
        }
        Change::PhonePaired { name, .. } => format!("Paired phone {name}"),
        Change::PhoneRemoved { name, .. } => format!("Removed phone {name}"),
        Change::UpdateCheck { on } => {
            format!("Update check {}", if *on { "on" } else { "off" })
        }
        Change::Effects { reduced } => {
            format!("Effects {}", if *reduced { "reduced" } else { "full" })
        }
        Change::Ambient { on } => {
            format!("Idle screen {}", if *on { "on" } else { "off" })
        }
        Change::SafeLook { on } => {
            format!("Safe look {}", if *on { "on" } else { "off" })
        }
        Change::ActiveTheme { id } => match id {
            Some(id) => format!("Theme {id}"),
            None => "Theme default".to_owned(),
        },
        Change::AllowCodeThemes { on } => {
            format!("Allow code themes {}", if *on { "on" } else { "off" })
        }
        Change::Setting { key, new, .. } => {
            format!("{key} = {}", new.as_deref().unwrap_or("unset"))
        }
        Change::Package { name, new, .. } => match new {
            Some(state) => format!("{name} {state}"),
            None => format!("{name} not seen"),
        },
        Change::Theme { id, old, new } => match (old, new) {
            (None, Some(new)) => format!("Installed theme {id} {new}"),
            (Some(_), Some(new)) => format!("Updated theme {id} to {new}"),
            _ => format!("Removed theme {id}"),
        },
        Change::Firmware { .. } => "Firmware changed".to_owned(),
        Change::Takeover { active } => {
            format!("Home takeover {}", if *active { "on" } else { "off" })
        }
    };
    match changes.len() {
        1 => one,
        n => format!("{one} and {} more", n - 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_changed_is_empty() {
        assert!(diff(&State::new(), &State::new()).is_empty());
    }

    #[test]
    fn reports_each_kind_of_change() {
        let old = State::new();
        let mut new = State::new();
        new.launcher.hidden.insert("com.example.a/.Main".into());
        new.launcher.update_check = false;
        new.launcher.reduced_effects = true;
        new.launcher.ambient_off = true;
        new.settings
            .global
            .insert("animator_duration_scale".into(), "0.5".into());
        new.packages
            .insert("com.example.t".into(), PackageState::Disabled);
        new.device.takeover = Some(true);
        let changes = diff(&old, &new);
        assert_eq!(changes.len(), 7, "{changes:?}");
        assert!(
            changes.contains(&Change::Ambient { on: false }),
            "{changes:?}"
        );
        assert_eq!(summary(&changes), "Hid com.example.a and 6 more");
    }

    /// The idle screen's switch, both ways, and its summary; off is not
    /// the default.
    #[test]
    fn the_idle_screen_switch_is_one_change_each_way() {
        assert!(!State::new().launcher.ambient_off);
        let on = State::new();
        let mut off = State::new();
        off.launcher.ambient_off = true;
        let changes = diff(&on, &off);
        assert_eq!(changes, [Change::Ambient { on: false }]);
        assert_eq!(summary(&changes), "Idle screen off");
        let changes = diff(&off, &on);
        assert_eq!(changes, [Change::Ambient { on: true }]);
        let mut safe = State::new();
        safe.launcher.safe_look = true;
        assert_eq!(diff(&State::new(), &safe), [Change::SafeLook { on: true }]);
        assert_eq!(summary(&[Change::SafeLook { on: true }]), "Safe look on");
        assert_eq!(summary(&changes), "Idle screen on");
    }

    /// Hiding a tile (an app or a built-in one) or showing it again is one
    /// `hidden` change, not also a removal or an addition; so is putting a
    /// built-in tile in a folder one `in_folder`.
    #[test]
    fn hiding_and_folders_report_only_that() {
        let mut old = State::new();
        old.launcher.order = vec![
            "com.example.a/.Main".into(),
            "about".into(),
            "settings".into(),
            "remote".into(),
            "panel:history".into(),
        ];
        let mut new = old.clone();
        new.launcher.order = vec!["folder:1".into(), "remote".into()];
        new.launcher.folders.insert(
            "folder:1".into(),
            crate::state::Folder {
                name: "RustTV".into(),
                apps: vec!["settings".into(), "panel:history".into()],
            },
        );
        new.launcher.hidden = ["com.example.a/.Main".into(), "about".into()].into();
        let changes = diff(&old, &new);
        assert_eq!(
            changes,
            [
                Change::FolderAdded {
                    folder: "folder:1".into(),
                    name: "RustTV".into(),
                },
                Change::InFolder {
                    tile: "settings".into(),
                    folder: "folder:1".into(),
                    name: "RustTV".into(),
                    inside: true,
                },
                Change::InFolder {
                    tile: "panel:history".into(),
                    folder: "folder:1".into(),
                    name: "RustTV".into(),
                    inside: true,
                },
                Change::Hidden {
                    tile: "about".into(),
                    hidden: true,
                },
                Change::Hidden {
                    tile: "com.example.a/.Main".into(),
                    hidden: true,
                },
            ]
        );
        // And back: shown again, out of the folder; still nothing added.
        let out = |tile: &str| Change::InFolder {
            tile: tile.into(),
            folder: "folder:1".into(),
            name: "RustTV".into(),
            inside: false,
        };
        assert_eq!(
            diff(&new, &old),
            [
                out("settings"),
                out("panel:history"),
                Change::FolderRemoved {
                    folder: "folder:1".into(),
                    name: "RustTV".into(),
                },
                Change::Hidden {
                    tile: "about".into(),
                    hidden: false,
                },
                Change::Hidden {
                    tile: "com.example.a/.Main".into(),
                    hidden: false,
                },
            ]
        );
    }

    #[test]
    fn phones_paired_and_removed_are_reported() {
        let (a, b) = ("aa".repeat(16), "bb".repeat(16));
        let mut old = State::new();
        old.launcher.phones.insert(a.clone(), "Pixel".into());
        let mut new = State::new();
        new.launcher.phones.insert(b.clone(), "iPhone".into());
        let changes = diff(&old, &new);
        assert_eq!(
            changes,
            vec![
                Change::PhonePaired {
                    id: b,
                    name: "iPhone".into()
                },
                Change::PhoneRemoved {
                    id: a,
                    name: "Pixel".into()
                },
            ]
        );
        assert_eq!(summary(&changes), "Paired phone iPhone and 1 more");
    }

    #[test]
    fn a_move_names_the_tiles_that_moved_and_new_apps_are_added() {
        let mut old = State::new();
        old.launcher.order = ["a.b/.A", "c.d/.C", "about"].map(String::from).to_vec();
        let mut new = State::new();
        new.launcher.order = ["c.d/.C", "a.b/.A", "e.f/.New", "about"]
            .map(String::from)
            .to_vec();
        assert_eq!(
            diff(&old, &new),
            vec![
                Change::Reordered {
                    moved: vec!["c.d/.C".into(), "a.b/.A".into()]
                },
                Change::Added {
                    tile: "e.f/.New".into()
                }
            ]
        );
        let mut added = old.clone();
        added.launcher.order.push("e.f/.New".into());
        assert_eq!(
            diff(&old, &added),
            vec![Change::Added {
                tile: "e.f/.New".into()
            }]
        );
        assert_eq!(
            diff(&added, &old),
            vec![Change::Removed {
                tile: "e.f/.New".into()
            }]
        );
    }

    /// A snapshot from before the RustTV Remote tile was recorded doesn't
    /// make it look added (or removed, going back); its moves count.
    #[test]
    fn the_remote_tile_is_never_added_or_removed_only_moved() {
        let mut old = State::new();
        old.launcher.order = ["a.b/.A", "about"].map(String::from).to_vec();
        let mut new = State::new();
        new.launcher.order = ["a.b/.A", "about", "remote"].map(String::from).to_vec();
        assert_eq!(diff(&old, &new), []);
        assert_eq!(diff(&new, &old), []);
        // Another tile added with it is still named.
        let mut both = new.clone();
        both.launcher.order.push("e.f/.New".into());
        assert_eq!(
            diff(&old, &both),
            vec![Change::Added {
                tile: "e.f/.New".into()
            }]
        );
        let mut moved = new.clone();
        moved.launcher.order = ["remote", "a.b/.A", "about"].map(String::from).to_vec();
        assert_eq!(
            diff(&new, &moved),
            vec![Change::Reordered {
                moved: vec!["remote".into(), "a.b/.A".into(), "about".into()]
            }]
        );
    }

    /// The same for History's panel tile, which snapshots before format 6
    /// leave out.
    #[test]
    fn the_history_tile_is_never_added_or_removed_only_moved() {
        let mut old = State::new();
        old.launcher.order = ["a.b/.A", "remote"].map(String::from).to_vec();
        let mut new = State::new();
        new.launcher.order = ["a.b/.A", "remote", "panel:history"]
            .map(String::from)
            .to_vec();
        assert_eq!(diff(&old, &new), []);
        assert_eq!(diff(&new, &old), []);
        let mut moved = new.clone();
        moved.launcher.order = ["panel:history", "a.b/.A", "remote"]
            .map(String::from)
            .to_vec();
        assert_eq!(
            diff(&new, &moved),
            vec![Change::Reordered {
                moved: vec!["panel:history".into(), "a.b/.A".into(), "remote".into()]
            }]
        );
    }

    fn folder(name: &str, apps: &[&str]) -> crate::state::Folder {
        crate::state::Folder {
            name: name.into(),
            apps: apps.iter().map(|app| (*app).to_owned()).collect(),
        }
    }

    #[test]
    fn making_a_folder_puts_apps_in_it_without_adding_or_removing_them() {
        let mut old = State::new();
        old.launcher.order = ["a.b/.A", "c.d/.C", "e.f/.E", "about"]
            .map(String::from)
            .to_vec();
        let mut new = State::new();
        new.launcher.order = ["folder:1", "e.f/.E", "about"].map(String::from).to_vec();
        new.launcher
            .folders
            .insert("folder:1".into(), folder("Games", &["c.d/.C", "a.b/.A"]));
        let changes = diff(&old, &new);
        let inside = |tile: &str| Change::InFolder {
            tile: tile.into(),
            folder: "folder:1".into(),
            name: "Games".into(),
            inside: true,
        };
        assert_eq!(
            changes,
            vec![
                Change::FolderAdded {
                    folder: "folder:1".into(),
                    name: "Games".into()
                },
                inside("c.d/.C"),
                inside("a.b/.A"),
            ]
        );
        assert_eq!(summary(&changes), "Made folder Games and 2 more");

        // Back out: the folder goes, the apps come out.
        let back = diff(&new, &old);
        assert_eq!(back.len(), 3, "{back:?}");
        assert!(back.contains(&Change::FolderRemoved {
            folder: "folder:1".into(),
            name: "Games".into()
        }));
    }

    #[test]
    fn moving_between_folders_renaming_and_reordering_inside_are_reported() {
        let mut old = State::new();
        old.launcher.order = ["folder:1", "folder:2"].map(String::from).to_vec();
        old.launcher.folders.insert(
            "folder:1".into(),
            folder("A", &["a.b/.A", "c.d/.C", "x.y/.X"]),
        );
        old.launcher
            .folders
            .insert("folder:2".into(), folder("B", &["e.f/.E"]));
        let mut new = old.clone();
        new.launcher
            .folders
            .insert("folder:1".into(), folder("Films", &["c.d/.C", "a.b/.A"]));
        new.launcher
            .folders
            .insert("folder:2".into(), folder("B", &["e.f/.E", "x.y/.X"]));
        assert_eq!(
            diff(&old, &new),
            vec![
                Change::Reordered {
                    moved: vec!["c.d/.C".into(), "a.b/.A".into()]
                },
                Change::InFolder {
                    tile: "x.y/.X".into(),
                    folder: "folder:1".into(),
                    name: "A".into(),
                    inside: false
                },
                Change::InFolder {
                    tile: "x.y/.X".into(),
                    folder: "folder:2".into(),
                    name: "B".into(),
                    inside: true
                },
                Change::FolderRenamed {
                    folder: "folder:1".into(),
                    old: "A".into(),
                    new: "Films".into()
                },
            ]
        );
    }

    #[test]
    fn one_and_unset_are_the_same_scale() {
        let old = State::new();
        let mut new = State::new();
        new.settings
            .global
            .insert("window_animation_scale".into(), "1.0".into());
        assert!(diff(&old, &new).is_empty());
    }

    #[test]
    fn active_theme_diff_and_summary() {
        let base = State::new();
        let mut themed = State::new();
        themed.launcher.active_theme = Some("user.coastal".into());
        assert_eq!(
            diff(&base, &themed),
            [Change::ActiveTheme {
                id: Some("user.coastal".into())
            }]
        );
        assert_eq!(summary(&diff(&base, &themed)), "Theme user.coastal");
        assert_eq!(diff(&themed, &base), [Change::ActiveTheme { id: None }]);
        assert_eq!(summary(&diff(&themed, &base)), "Theme default");
    }
}
