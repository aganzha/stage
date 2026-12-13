// SPDX-FileCopyrightText: 2024 Aleksey Ganzha <aganzha@yandex.ru>
//
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::status_view::view::Switch;
use crate::Diff;
use std::collections::HashMap;
use std::path::PathBuf;

/// Which files and hunks are expanded.
///
/// Collected from a rendered Diff before it is erased from the buffer,
/// applied to a freshly built Diff before it is rendered. This replaces
/// the old hunk-by-hunk "reconciliation" machinery: instead of reusing
/// rendered views (and fighting stale line numbers, tags and buffer
/// state), the section is erased and rendered anew, carrying over only
/// the expansion state.
pub struct Expansion {
    files: HashMap<PathBuf, bool>,
    hunks: HashMap<(PathBuf, String), bool>,
}

pub fn snapshot(diff: &Diff) -> Expansion {
    let mut files = HashMap::new();
    let mut hunks = HashMap::new();
    for file in &diff.files {
        files.insert(file.path.clone(), file.view.is_expanded());
        for hunk in &file.hunks {
            hunks.insert(
                (file.path.clone(), hunk.header.clone()),
                hunk.view.is_expanded(),
            );
        }
    }
    Expansion { files, hunks }
}

pub fn apply(diff: &mut Diff, snapshot: &Expansion) {
    for file in &mut diff.files {
        // files are collapsed by default
        if snapshot.files.get(&file.path).copied().unwrap_or(false) {
            file.view.set_switch(true);
        }
        for hunk in &mut file.hunks {
            // hunks are expanded by default
            if !snapshot
                .hunks
                .get(&(file.path.clone(), hunk.header.clone()))
                .copied()
                .unwrap_or(true)
            {
                // NOTE: set Switch directly, not set_switch(false):
                // PendingCollapsion still renders children once (deletion
                // pass for Settled views), which on fresh (Display::None)
                // views would insert the lines of a collapsed hunk.
                hunk.view.switch.replace(Switch::Collapsed);
            }
        }
    }
}
