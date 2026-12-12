// db.rs — per-worktree Postgres DB and .env/db.json rewriting.
//
// db_clone: clone the main DB (hmxmain) into a per-branch DB via `createdb -T`,
// falling back to dump/restore when the template clone fails (source DB in use).
// Same credential flow as dcw: read DATABASE_* from the main repo's hmx/.env.

use crate::config::Config;
use std::path::Path;
use std::process::Command;

/// Read KEY=VALUE from a .env file (empty string if missing/unreadable).
pub fn env_value(path: &Path, key: &str) -> String {
    let Ok(text) = std::fs::read_to_string(path) else {
        return String::new();
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((name, value)) = line.split_once('=') {
            if name.trim() == key {
                return value.trim().trim_matches('"').to_string();
            }
        }
    }
    String::new()
}

struct Conn {
    user: String,
    password: String,
    host: String,
    port: String,
}

/// Credentials from the main repo's hmx/.env, with dcw's defaults.
fn conn_vars(cfg: &Config) -> Conn {
    let env_file = cfg.repo.join("hmx/.env");
    Conn {
        user: env_value(&env_file, "DATABASE_USER"),
        password: env_value(&env_file, "DATABASE_PASSWORD"),
        host: {
            let h = env_value(&env_file, "DATABASE_HOST");
            if h.is_empty() { "127.0.0.1".into() } else { h }
        },
        port: {
            let p = env_value(&env_file, "DATABASE_PORT");
            if p.is_empty() { "5432".into() } else { p }
        },
    }
}

/// The default DATABASE name, from db.json's default.NAME, else .env DATABASE_NAME.
fn default_db_name(cfg: &Config) -> String {
    let dbjson = cfg.repo.join("hmx/hmx/db.json");
    if let Ok(text) = std::fs::read_to_string(&dbjson) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(name) = v
                .get("default")
                .and_then(|d| d.get("NAME"))
                .and_then(|n| n.as_str())
            {
                return name.to_string();
            }
        }
    }
    env_value(&cfg.repo.join("hmx/.env"), "DATABASE_NAME")
}

/// Run psql with the given args under PGPASSWORD; returns success.
#[allow(dead_code)]
fn psql(conn: &Conn, args: &[&str]) -> bool {
    Command::new("psql")
        .env("PGPASSWORD", &conn.password)
        .args(["-w", "-h", &conn.host, "-p", &conn.port, "-U", &conn.user])
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn db_exists(conn: &Conn, name: &str) -> bool {
    let out = Command::new("psql")
        .env("PGPASSWORD", &conn.password)
        .args(["-w", "-h", &conn.host, "-p", &conn.port, "-U", &conn.user, "-d", "postgres", "-Atqc"])
        .arg(format!("SELECT 1 FROM pg_database WHERE datname = '{name}'"))
        .output();
    match out {
        Ok(o) => o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "1",
        Err(_) => false,
    }
}

/// Clone the main DB into the branch's DB. Never fatal to the caller's flow if tools
/// are missing (dcw skips DB clone when psql is absent).
///
/// Returns its log lines instead of printing them so `dcw new` can run the clone on a
/// thread alongside the worktree checkout and print both cleanly when they are done.
/// The bool says whether this call created the DB, so a failed checkout can drop it.
pub fn db_clone(cfg: &Config, branch: &str) -> (Vec<String>, bool) {
    let mut out = Vec::new();
    let dst = cfg.db_name(branch);
    let Some(conn) = (crate::process::which("psql").is_some()).then(|| conn_vars(cfg)) else {
        out.push("  db:      psql not found; DB clone skipped".into());
        return (out, false);
    };

    if db_exists(&conn, &dst) {
        out.push(format!("  db:      {dst} already exists"));
        return (out, false);
    }
    let src = default_db_name(cfg);
    // The source must exist BEFORE either path runs: `createdb -T` would fail with a
    // different-looking error and the dump/restore fallback would then build an empty
    // DB and report success. Report the real problem and create nothing.
    if !db_exists(&conn, &src) {
        out.push(format!(
            "  db:      source DB '{src}' does not exist on {}:{} — no clone created for {dst}",
            conn.host, conn.port
        ));
        out.push("  db:      fix hmx/.env DATABASE_NAME (or hmx/hmx/db.json default.NAME) to a DB that exists".into());
        return (out, false);
    }
    out.push(format!("  db:      cloning {src} -> {dst}"));

    // fast path: template clone
    let createdb = Command::new("createdb")
        .env("PGPASSWORD", &conn.password)
        .args(["-w", "-h", &conn.host, "-p", &conn.port, "-U", &conn.user, "-T", &src, &dst])
        .output();
    let createdb_ok = createdb.as_ref().map(|o| o.status.success()).unwrap_or(false);
    if createdb_ok {
        return (out, true);
    }
    // Report why, instead of guessing "in use": the usual cause IS an open connection
    // to the template, but it can equally be a permission or version problem.
    let reason = createdb
        .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_string())
        .unwrap_or_else(|e| e.to_string());
    out.push(format!("  db:      template clone failed; retrying with dump/restore ({reason})"));

    // fallback: plain create + dump/restore
    let plain = Command::new("createdb")
        .env("PGPASSWORD", &conn.password)
        .args(["-w", "-h", &conn.host, "-p", &conn.port, "-U", &conn.user, &dst])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !plain {
        out.push(format!("  db:      create failed; giving up on {dst}"));
        return (out, false);
    }

    // pg_dump | psql. pg_dump's own exit status is the one that matters: when it fails
    // its stdout is empty, so psql consumes nothing and exits 0 — checking psql alone
    // reads that as a successful restore of an empty DB.
    let mut dump = match Command::new("pg_dump")
        .env("PGPASSWORD", &conn.password)
        .args(["-w", "-h", &conn.host, "-p", &conn.port, "-U", &conn.user, "--no-owner", "--no-privileges", &src])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(d) => d,
        Err(e) => {
            drop_db(&conn, &dst);
            out.push(format!("  db:      pg_dump could not run ({e}); {dst} dropped"));
            return (out, false);
        }
    };
    let stdout = dump.stdout.take().expect("stdout is piped");
    let restored = Command::new("psql")
        .env("PGPASSWORD", &conn.password)
        .args(["-w", "-h", &conn.host, "-p", &conn.port, "-U", &conn.user, "-d", &dst, "-q"])
        .stdin(stdout)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    let dumped = dump.wait().map(|s| s.success()).unwrap_or(false);
    if !dumped || !restored {
        // Half-restored data is worse than none: the worktree must not run against a
        // partial clone that looks like a real one.
        drop_db(&conn, &dst);
        let which = if !dumped { "pg_dump failed" } else { "restore into {dst} failed" };
        out.push(format!("  db:      {which}; {dst} dropped — worktree has NO database"));
        return (out, false);
    }
    (out, true)
}

/// Drop a DB, ignoring failure (`--if-exists`): used to remove a clone that turned out
/// incomplete, so a partial copy never masquerades as a usable database.
fn drop_db(conn: &Conn, name: &str) {
    let _ = Command::new("dropdb")
        .env("PGPASSWORD", &conn.password)
        .args(["-w", "-h", &conn.host, "-p", &conn.port, "-U", &conn.user, "--if-exists", name])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// True when the branch's DB exists right now. `start` uses it to decide whether a
/// failed clone (or no clone at all) should stop the server from coming up.
pub fn db_ready(cfg: &Config, branch: &str) -> bool {
    if crate::process::which("psql").is_none() {
        return false;
    }
    db_exists(&conn_vars(cfg), &cfg.db_name(branch))
}

/// Drop the branch's DB. Non-fatal (dcw warns and keeps the DB on failure).
///
/// `note` receives each phase the drop passes through, so a caller drawing a progress
/// block can show it on its own row instead of interleaving plain lines.
pub fn db_drop(cfg: &Config, branch: &str, note: &dyn Fn(&str)) {
    let dst = cfg.db_name(branch);
    let Some(conn) = (crate::process::which("dropdb").is_some()).then(|| conn_vars(cfg)) else {
        note("dropdb not found; DB kept");
        return;
    };
    if !db_exists(&conn, &dst) {
        note("no DB to drop");
        return;
    }
    note(&format!("dropping {dst}"));
    let ok = Command::new("dropdb")
        .env("PGPASSWORD", &conn.password)
        .args(["-w", "-h", &conn.host, "-p", &conn.port, "-U", &conn.user, "--if-exists", &dst])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        note(&format!("warning: dropdb failed for {dst} (left in place)"));
    }
}

/// Set/add a KEY=VALUE line in a .env file. Returns (path existed, new value).
fn set_env_line(env_file: &Path, key: &str, value: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(env_file) else {
        return false;
    };
    let mut out: Vec<String> = Vec::new();
    let mut seen = false;
    let target = format!("{key}=");
    for line in text.lines() {
        if line.starts_with(&target) {
            out.push(target.clone() + value);
            seen = true;
        } else {
            out.push(line.to_string());
        }
    }
    if !seen {
        out.push(format!("{key}={value}"));
    }
    let mut s = out.join("\n");
    s.push('\n');
    std::fs::write(env_file, s).is_ok()
}

/// Point the worktree db.json default.NAME at the branch's DB.
fn set_db_json(cfg: &Config, branch: &str) {
    let dbjson = cfg.dir_for(branch).join("hmx/hmx/db.json");
    let dst = cfg.db_name(branch);
    let Ok(text) = std::fs::read_to_string(&dbjson) else {
        eprintln!("  db.json: {} not found; skipped", dbjson.display());
        return;
    };
    let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return;
    };
    if let Some(def) = v.get_mut("default") {
        def["NAME"] = serde_json::Value::String(dst.clone());
    }
    if let Ok(s) = serde_json::to_string_pretty(&v) {
        let _ = std::fs::write(&dbjson, s + "\n");
    }
}

/// Point the worktree .env's DATABASE_NAME at the branch DB, and give the worktree a
/// distinct HMX_INSTANCE_NAMESPACE (the Redis isolation key), all in one pass. Returns
/// (db_name, namespace) for the caller's summary line, or None when .env is missing
/// (already reported on stderr).
pub fn set_worktree_env(cfg: &Config, branch: &str) -> Option<(String, String)> {
    let env_file = cfg.dir_for(branch).join("hmx/.env");
    let dst = cfg.db_name(branch);

    // Namespace: <main-ns>-<db> (dcw prefixes the main repo's namespace when set).
    let main_ns = env_value(&cfg.repo.join("hmx/.env"), "HMX_INSTANCE_NAMESPACE");
    let ns = if main_ns.is_empty() { dst.clone() } else { format!("{main_ns}-{dst}") };

    if !set_env_line(&env_file, "DATABASE_NAME", &dst) {
        eprintln!("  .env:    {} not found; skipped", env_file.display());
        return None;
    }

    set_env_line(&env_file, "HMX_INSTANCE_NAMESPACE", &ns);
    set_db_json(cfg, branch);
    Some((dst, ns))
}

/// Copy the private per-user files/dirs from the main repo into a fresh worktree and
/// git-exclude them so they never get committed. Returns how many landed, so `dcw new`
/// can print one summary line instead of one per path.
pub fn copy_private_paths(cfg: &Config, branch: &str) -> usize {
    let wt = cfg.dir_for(branch);
    let mut copied = 0usize;
    for name in [".agents", ".claude", ".vscode", "AGENTS.md", "CLAUDE.md", "hmx/hmx/db.json"] {
        let src = cfg.repo.join(name);
        let dst = wt.join(name);
        if !src.exists() {
            continue;
        }
        if !dst.exists() {
            if let Some(parent) = dst.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            // Dir entries (.agents, .claude, .vscode) need a recursive copy —
            // std::fs::copy only handles files and fails silently on a directory.
            match copy_tree(&src, &dst) {
                Ok(()) => copied += 1,
                Err(e) => eprintln!("  copy:    warning: {src:?} -> {dst:?} failed: {e}"),
            }
        }
        add_git_exclude(&wt, name);
    }
    if sync_claude_md(cfg, &wt) {
        copied += 1;
    }
    copied
}

/// Recursive copy (like `cp -a`): files, directories and symlinks.
fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(src)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, dst)?;
        return Ok(());
    }
    if meta.is_dir() {
        std::fs::create_dir_all(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            copy_tree(&entry.path(), &dst.join(entry.file_name()))?;
        }
        return Ok(());
    }
    std::fs::copy(src, dst)?;
    Ok(())
}

/// Mirror $REPO/CLAUDE.md into the worktree (skip-worktree), same as dcw: this clone
/// tracks a symlink, so a fresh worktree would otherwise show /shared's content.
/// Sync the main repo's CLAUDE.md into the worktree, git-excluded and marked
/// skip-worktree so the copy never shows up as a change. True when a copy was made.
fn sync_claude_md(cfg: &Config, wt: &std::path::Path) -> bool {
    let src = cfg.repo.join("CLAUDE.md");
    if !src.is_file() || std::fs::symlink_metadata(&src).map(|m| m.file_type().is_symlink()).unwrap_or(true)
    {
        return false;
    }
    let dst = wt.join("CLAUDE.md");
    let identical = dst.is_file()
        && !std::fs::symlink_metadata(&dst).map(|m| m.file_type().is_symlink()).unwrap_or(false)
        && std::fs::read(&src).ok() == std::fs::read(&dst).ok();
    if identical {
        return false;
    }
    let _ = std::fs::remove_file(&dst);
    let copied = std::fs::copy(&src, &dst).is_ok();
    add_git_exclude(wt, "CLAUDE.md");
    let _ = crate::git::git_status(wt, &["update-index", "--skip-worktree", "CLAUDE.md"]);
    copied
}

/// Add a path to the worktree-local git exclude file (~/.git/info/exclude).
fn add_git_exclude(wt: &Path, name: &str) {
    let ok = Command::new("git")
        .arg("-C")
        .arg(wt)
        .args(["rev-parse", "--git-path", "info/exclude"])
        .output();
    let Ok(out) = ok else { return };
    if !out.status.success() {
        return;
    }
    let mut exclude = Path::new(String::from_utf8_lossy(&out.stdout).trim()).to_path_buf();
    if !exclude.is_absolute() {
        exclude = wt.join(exclude);
    }
    if let Ok(text) = std::fs::read_to_string(&exclude) {
        let entry = format!("/{name}");
        if text.lines().any(|l| l == entry) {
            return;
        }
        let mut s = text;
        if !s.ends_with('\n') {
            s.push('\n');
        }
        s.push_str(&entry);
        s.push('\n');
        let _ = std::fs::write(&exclude, s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Put stub psql/createdb/pg_dump/dropdb first on PATH for the duration of a test,
    /// with the real PATH appended so `git` (used by sibling tests) still resolves.
    /// Restored on drop, panic included.
    struct StubPath {
        original: std::ffi::OsString,
        dir: std::path::PathBuf,
    }

    impl StubPath {
        fn install(dir: &Path) -> StubPath {
            let original = std::env::var_os("PATH").unwrap_or_default();
            let mut joined = dir.as_os_str().to_os_string();
            joined.push(":");
            joined.push(&original);
            std::env::set_var("PATH", joined);
            StubPath { original, dir: dir.to_path_buf() }
        }
    }

    impl Drop for StubPath {
        fn drop(&mut self) {
            std::env::set_var("PATH", &self.original);
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn clone_never_fakes_success() {
        let root = std::env::temp_dir().join(format!("dcw-test-db-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();

        // One stub for every tool: behaviour by argv[0]. Existence probes print 1 only
        // for the DB named in $DCW_TEST_EXISTS; the destination always reads as absent.
        let stub = bin.join("stub");
        std::fs::write(
            &stub,
            r#"#!/bin/sh
case "$(basename "$0")" in
  psql)
    case "$*" in
      *"datname = '$DCW_TEST_EXISTS'"*) echo 1; exit 0 ;;
    esac
    exit 0 ;;
  createdb)
    case "$*" in *" -T "*) echo "template failed" >&2; exit 1 ;; esac
    : > "$DCW_TEST_CREATEDB_MARKER"; exit 0 ;;
  pg_dump) exit 1 ;;
  dropdb) : > "$DCW_TEST_DROP_MARKER"; exit 0 ;;
esac
exit 0
"#,
        )
        .unwrap();
        // Without the exec bit `Command::new("psql")` fails with EACCES and every
        // existence probe reads as "missing".
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        for tool in ["psql", "createdb", "pg_dump", "dropdb"] {
            std::os::unix::fs::symlink(&stub, bin.join(tool)).unwrap();
        }
        let _path = StubPath::install(&bin);
        std::env::set_var("DCW_TEST_CREATEDB_MARKER", root.join("createdb.ran"));
        std::env::set_var("DCW_TEST_DROP_MARKER", root.join("drop.ran"));

        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join("hmx/hmx")).unwrap();
        std::fs::write(repo.join("hmx/.env"), "DATABASE_USER=u\nDATABASE_PASSWORD=p\n").unwrap();
        let cfg = Config {
            repo: repo.clone(),
            venv: root.join("venv"),
            base: "main".into(),
            port_base: 4200,
            port_max: 4300,
            domain: None,
            user: "t".into(),
            celery_enabled: false,
            celery_queues: String::new(),
            celery_concurrency: 2,
            celery_loglevel: "INFO".into(),
            config_file: root.join("config"),
            state_dir: root.join("state"),
            logs_dir: root.join("state/logs"),
            reg_file: root.join("state/ports.json"),
            lock_dir: root.join("state/.lock"),
            celery_state_dir: root.join("state/celery"),
            wt_dir: root.join("wt"),
        };
        let set_src = |name: &str| {
            std::fs::write(
                repo.join("hmx/hmx/db.json"),
                format!("{{\"default\": {{\"NAME\": \"{name}\"}}}}"),
            )
            .unwrap();
        };

        // 1. Source DB missing: clone nothing, say so, never create a DB.
        set_src("missing_src");
        std::env::set_var("DCW_TEST_EXISTS", "nothing_here");
        let (lines, created) = db_clone(&cfg, "wt_db");
        assert!(!created, "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("does not exist")), "{lines:?}");
        assert!(!root.join("createdb.ran").exists(), "no DB may be created when the source is absent");

        // 2. Source present but pg_dump fails: the destination must be DROPPED, not
        //    left as an empty DB that looks like a successful clone (psql exits 0 on
        //    empty stdin, which is what made the old code report success).
        set_src("real_src");
        std::env::set_var("DCW_TEST_EXISTS", "real_src");
        let (lines, created) = db_clone(&cfg, "wt_db");
        assert!(!created, "{lines:?}");
        assert!(
            root.join("createdb.ran").exists(),
            "the fallback did try to create it"
        );
        assert!(root.join("drop.ran").exists(), "an incomplete clone must be dropped");
        assert!(lines.iter().any(|l| l.contains("dropped")), "{lines:?}");

        std::env::remove_var("DCW_TEST_EXISTS");
        std::env::remove_var("DCW_TEST_CREATEDB_MARKER");
        std::env::remove_var("DCW_TEST_DROP_MARKER");
        let _ = std::fs::remove_dir_all(&root);
    }
}