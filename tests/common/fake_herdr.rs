//! A fake `herdr` executable for tests. It never touches the real herdr session.
#![allow(dead_code)]

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

const SCRIPT: &str = r#"#!/bin/sh
dir="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
printf '%s\n' "$*" >> "$dir/calls"
if [ -f "$dir/hang" ]; then
    sleep 30 &
    printf '%s\n' "$!" >> "$dir/sleeper"
    wait
fi
if [ -f "$dir/fail" ]; then
    want="$(cat "$dir/fail")"
    if [ "$want" = "all" ] || [ "$want" = "$1 $2" ]; then
        printf 'fake failure\n' >&2
        exit 3
    fi
fi
if [ "$#" -eq 0 ]; then
    printf 'tui %s\n' "$$" >> "$dir/tui"
    if [ -n "$DILO_TTY_HELPER" ] && [ -n "$DILO_TTY_LOG" ]; then
        "$DILO_TTY_HELPER"
        exit $?
    fi
    sleep 30 &
    child=$!
    trap 'kill "$child" 2>/dev/null; exit 0' TERM HUP INT
    wait "$child"
    exit 0
fi
case "$1 $2" in
"tab list")
    printf '{"id":"cli:tab:list","result":{"tabs":['
    first=1
    while read -r ws id num foc; do
        [ -z "$ws" ] && continue
        if [ "$first" -eq 0 ]; then printf ','; fi
        first=0
        if [ "$foc" = "1" ]; then f=true; else f=false; fi
        printf '{"agent_status":"unknown","focused":%s,"label":"%s","number":%s,"pane_count":1,"tab_id":"%s","workspace_id":"%s"}' "$f" "$num" "$num" "$id" "$ws"
    done < "$dir/state"
    printf ']},"type":"tab_list"}\n'
    ;;
"tab focus")
    [ -n "$3" ] || exit 2
    tmp="$dir/state.tmp"
    : > "$tmp"
    found=0
    while read -r ws id num foc; do
        [ -z "$ws" ] && continue
        if [ "$id" = "$3" ]; then foc=1; found=1; else foc=0; fi
        printf '%s %s %s %s\n' "$ws" "$id" "$num" "$foc" >> "$tmp"
    done < "$dir/state"
    [ "$found" -eq 1 ] || { rm -f "$tmp"; exit 4; }
    mv "$tmp" "$dir/state"
    printf '{"id":"cli:tab:focus","result":{"type":"tab_focus"}}\n'
    ;;
"tab close")
    [ -n "$3" ] || exit 2
    tmp="$dir/state.tmp"
    : > "$tmp"
    was_focused=0
    ws_of=""
    while read -r ws id num foc; do
        [ -z "$ws" ] && continue
        if [ "$id" = "$3" ]; then
            ws_of="$ws"
            if [ "$foc" = "1" ]; then was_focused=1; fi
        else
            printf '%s %s %s %s\n' "$ws" "$id" "$num" "$foc" >> "$tmp"
        fi
    done < "$dir/state"
    if [ "$was_focused" = "1" ] && [ -n "$ws_of" ]; then
        tmp2="$dir/state.tmp2"
        : > "$tmp2"
        picked=0
        while read -r ws id num foc; do
            [ -z "$ws" ] && continue
            if [ "$ws" = "$ws_of" ] && [ "$picked" -eq 0 ]; then foc=1; picked=1; else foc=0; fi
            printf '%s %s %s %s\n' "$ws" "$id" "$num" "$foc" >> "$tmp2"
        done < "$tmp"
        mv "$tmp2" "$tmp"
    fi
    mv "$tmp" "$dir/state"
    printf '{"id":"cli:tab:close","result":{"type":"tab_close"}}\n'
    ;;
*)
    printf 'fake herdr: unknown command: %s\n' "$*" >&2
    exit 2
    ;;
esac
"#;

pub struct FakeHerdr {
    pub dir: PathBuf,
    pub bin: PathBuf,
}

impl FakeHerdr {
    /// Writes the executable and an initial `(workspace, tab_id, number, focused)` state.
    pub fn new(dir: &Path, tabs: &[(&str, &str, u32, bool)]) -> Self {
        fs::create_dir_all(dir).expect("create fake herdr dir");
        let bin = dir.join("herdr");
        fs::write(&bin, SCRIPT).expect("write fake herdr");
        let mut perms = fs::metadata(&bin)
            .expect("fake herdr metadata")
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&bin, perms).expect("chmod fake herdr");
        let state: String = tabs
            .iter()
            .map(|(ws, id, number, focused)| format!("{ws} {id} {number} {}\n", u8::from(*focused)))
            .collect();
        fs::write(dir.join("state"), state).expect("write fake herdr state");
        fs::write(dir.join("calls"), "").expect("write fake herdr calls");
        Self {
            dir: dir.to_path_buf(),
            bin,
        }
    }

    pub fn path_env(&self) -> String {
        format!(
            "{}:{}",
            self.dir.display(),
            std::env::var("PATH").unwrap_or_default()
        )
    }

    pub fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.dir.join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    pub fn clear_calls(&self) {
        let _ = fs::write(self.dir.join("calls"), "");
    }

    pub fn state(&self) -> String {
        fs::read_to_string(self.dir.join("state")).unwrap_or_default()
    }

    pub fn focus(&self) -> Option<String> {
        self.state().lines().find_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            (fields.len() == 4 && fields[3] == "1").then(|| fields[1].to_owned())
        })
    }

    pub fn set_hang(&self, on: bool) {
        let path = self.dir.join("hang");
        if on {
            let _ = fs::write(path, "");
        } else {
            let _ = fs::remove_file(path);
        }
    }

    /// Fails matching commands such as `"tab list"`, or everything with `"all"`.
    pub fn set_fail(&self, what: Option<&str>) {
        let path = self.dir.join("fail");
        match what {
            Some(what) => {
                let _ = fs::write(path, what);
            }
            None => {
                let _ = fs::remove_file(path);
            }
        }
    }

    pub fn sleeper_pids(&self) -> Vec<u32> {
        fs::read_to_string(self.dir.join("sleeper"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.trim().parse().ok())
            .collect()
    }

    pub fn clear_sleepers(&self) {
        let _ = fs::remove_file(self.dir.join("sleeper"));
    }
}
