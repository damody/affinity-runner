use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
static STOP: AtomicBool = AtomicBool::new(false);
unsafe extern "system" fn stop(event: u32) -> i32 {
    if event > 1 {
        return 0;
    }
    STOP.store(true, Ordering::Relaxed);
    1
}
#[derive(Serialize, Deserialize)]
struct Entry {
    before: State,
    after: State,
    hard: bool,
}
fn lock(dir: &Path, create: bool) -> R<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    Ok(fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(create)
        .share_mode(0)
        .open(dir.join("watch-v2.lock"))?)
}
fn recover(dir: &Path) -> R<i32> {
    let live: BTreeSet<_> = processes()?.into_iter().map(|(pid, _)| pid).collect();
    let mut errors = 0;
    for f in fs::read_dir(dir)? {
        let file = f?.path();
        if file.extension().is_none_or(|x| x != "json") {
            continue;
        }
        let done = file.with_extension("done");
        if done.try_exists()? {
            if fs::read(&done)? != b"true" {
                errors += 1;
                eprintln!("invalid completion record {}", done.display());
                continue;
            }
            continue;
        }
        let result = (|| -> R<()> {
            let e: Entry = serde_json::from_slice(&fs::read(&file)?)?;
            let expected = format!("{}-{}.json", e.before.pid, e.before.created);
            let mut original = e.after.clone();
            if e.hard {
                original.primary_mask_hex = e.before.primary_mask_hex.clone()
            } else {
                original.sets = e.before.sets.clone()
            }
            if file != dir.join(expected) || original != e.before || e.before.pid <= 4 {
                return Err("invalid journal identity or scope".into());
            }
            if !live.contains(&e.before.pid) {
                return Ok(());
            }
            let (h, s) = match open(&e.before.pid.to_string(), true) {
                Ok(v) => v,
                Err(err) => {
                    if !processes()?.iter().any(|x| x.0 == e.before.pid) {
                        return Ok(());
                    }
                    return Err(err);
                }
            };
            if s.created != e.before.created || s == e.before {
                return Ok(());
            }
            if s != e.after || e.before.image != s.image || e.before.pid != s.pid {
                return Err("settings changed; skipped".into());
            }
            let mut critical = 0;
            check(
                unsafe { IsProcessCritical(h.0, &mut critical) },
                "critical check",
            )?;
            if critical != 0 || state(h.0, s.pid)? != s {
                return Err("critical or changed".into());
            }
            write_state(h.0, &e.before, e.hard)?;
            eprintln!("restored {}", s.pid);
            Ok(())
        })();
        if let Err(err) = result.and_then(|()| save(&done, &true)) {
            errors += 1;
            eprintln!("{}: {err}", file.display())
        }
    }
    Ok(if errors == 0 { 0 } else { 1 })
}
fn processes() -> R<Vec<(u32, String)>> {
    unsafe {
        let snap = Handle::new(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0), "snapshot")?;
        let mut e = PROCESSENTRY32W::default();
        e.dwSize = size_of_val(&e) as _;
        check(Process32FirstW(snap.0, &mut e), "first")?;
        let mut out = vec![];
        loop {
            let n = e
                .szExeFile
                .iter()
                .position(|&x| x == 0)
                .unwrap_or(e.szExeFile.len());
            out.push((e.th32ProcessID, String::from_utf16_lossy(&e.szExeFile[..n])));
            if Process32NextW(snap.0, &mut e) == 0 {
                if GetLastError() != ERROR_NO_MORE_FILES {
                    return Err(io::Error::last_os_error().into());
                }
                break;
            }
        }
        Ok(out)
    }
}
struct Policy<'a> {
    reserved: Topo,
    all: &'a Topo,
    hybrid: bool,
    shared_l3: bool,
    dir: &'a Path,
    apply: bool,
    owner_handle: HANDLE,
}
impl Policy<'_> {
    fn change(&self, h: HANDLE, s: State, owner: bool) -> R<()> {
        let mut critical = 0;
        check(
            unsafe { IsProcessCritical(h, &mut critical) },
            "critical check",
        )?;
        if critical != 0 {
            return Err("critical process".into());
        }
        let mut want = s.clone();
        let mask = usize::from_str_radix(&s.primary_mask_hex, 16)?;
        let hard = s.groups.len() == 1
            && mask != 0
            && (unsafe { GetActiveProcessorGroupCount() } == 1
                || Some(&mask) != masks(self.all).get(&s.groups[0]));
        if hard {
            let reserved = masks(&self.reserved)
                .get(&s.groups[0])
                .copied()
                .unwrap_or(0);
            let next = if owner {
                if masks(&self.reserved).len() != 1 {
                    return Err("owner group mismatch".into());
                }
                reserved
            } else {
                mask & !reserved
            };
            if next == 0 {
                return Err("no eligible CPUs remain in group".into());
            }
            want.primary_mask_hex = format!("{next:x}");
        } else {
            if !self.hybrid {
                return Err(
                    "cannot restore multi-group hard mask; hybrid allows CPU Sets preference"
                        .into(),
                );
            }
            want.sets = self
                .all
                .iter()
                .filter(|c| {
                    self.reserved.contains(c) == owner
                        && (owner || s.sets.is_empty() || s.sets.contains(&c.set))
                })
                .map(|c| c.set)
                .collect();
            if want.sets.is_empty() {
                return Err("no eligible CPU Sets remain".into());
            }
            want.sets.sort();
        }
        if want == s
            && !(self.shared_l3
                && owner
                && self.apply
                && !self
                    .dir
                    .join(format!("{}-{}.json", s.pid, s.created))
                    .exists())
        {
            return Ok(());
        }
        let file = self.dir.join(format!("{}-{}.json", s.pid, s.created));
        let entry = Entry {
            before: s,
            after: want,
            hard,
        };
        if self.apply {
            if !file.exists() {
                save(&file, &entry)?
            } else {
                let saved: Entry = serde_json::from_slice(&fs::read(&file)?)?;
                if (!(self.shared_l3 && owner) && saved.before != entry.before)
                    || saved.hard != hard
                    || saved.after != entry.after
                {
                    return Err("external change conflicts with journal".into());
                }
            }
            if state(h, entry.before.pid)? != entry.before {
                return Err("state changed".into());
            }
            if STOP.load(Ordering::Relaxed)
                || self.dir.join("STOP").exists()
                || unsafe { WaitForSingleObject(self.owner_handle, 0) } != WAIT_TIMEOUT
            {
                return Err("watch ended".into());
            }
            if entry.before != entry.after {
                write_state(h, &entry.after, hard)?;
            }
        }
        eprintln!(
            "{} {} {} {} {}",
            if self.apply { "verified" } else { "preview" },
            if owner { "owner" } else { "exclude" },
            entry.before.pid,
            if hard { "hard" } else { "sets preference" },
            entry.before.image
        );
        Ok(())
    }
}
// Keep the named object alive until all restore attempts finish.
fn machine_guard() -> R<Handle> {
    let name: Vec<u16> = r"Global\AffinityRunner.Watch.Writer.v1"
        .encode_utf16()
        .chain([0])
        .collect();
    unsafe {
        SetLastError(0);
        let raw = CreateMutexW(null(), 0, name.as_ptr());
        let code = GetLastError();
        let guard = Handle::new(raw, "watch writer guard")?;
        if code == ERROR_ALREADY_EXISTS {
            return Err("another affinity writer is active across directories".into());
        }
        Ok(guard)
    }
}
// Persist the recovery obligation independently of the caller's working directory.
// All accesses happen under the same named guard, including manual apply/restore.
fn pending() -> R<PathBuf> {
    let root = PathBuf::from(env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA missing")?);
    if !root.is_absolute() {
        return Err("invalid LOCALAPPDATA".into());
    }
    Ok(root.join("AffinityRunner-watch-pending-v1.json"))
}
pub(super) fn writer(retry: Option<&Path>) -> R<Handle> {
    let guard = machine_guard()?;
    let file = pending()?;
    if file.try_exists()? {
        let dir: PathBuf = serde_json::from_slice(&fs::read(&file)?)
            .map_err(|e| format!("invalid pending journal pointer {}: {e}", file.display()))?;
        if retry.map(fs::canonicalize).transpose()?.as_ref() != Some(&dir) {
            return Err(
                format!("unfinished watch; recover {} --apply first", dir.display()).into(),
            );
        }
    }
    Ok(guard)
}
fn arm(dir: &Path) -> R<()> {
    let file = pending()?;
    if !file.try_exists()? {
        save(&file, &fs::canonicalize(dir)?)?
    }
    Ok(())
}
fn finish(dir: &Path) -> R<i32> {
    let status = recover(dir)?;
    if status == 0 {
        fs::remove_file(pending()?)?
    } else {
        eprintln!(
            "recovery incomplete; pending journal retained at {}",
            dir.display()
        )
    }
    Ok(status)
}
pub fn watch(a: &[String], all: &Topo) -> R<i32> {
    if a[0] == "recover" {
        if a.len() != 3 || a[2] != "--apply" {
            return Err("recover DIR --apply".into());
        }
        let _writer = writer(Some(Path::new(&a[1])))?;
        let _guard = lock(Path::new(&a[1]), false)?;
        arm(Path::new(&a[1]))?;
        return finish(Path::new(&a[1]));
    }
    if a.len() < 5 || !matches!(a[3].as_str(), "hard" | "hybrid") {
        return Err("see --help".into());
    }
    if a[4].starts_with("--") {
        return Err("missing journal directory".into());
    }
    let apply = a.last().unwrap() == "--apply";
    let only = match &a[5..a.len() - usize::from(apply)] {
        [] => None,
        [flag, x] if flag == "--only" => Some(x),
        _ => return Err("invalid watch options".into()),
    };
    let _writer = if apply { Some(writer(None)?) } else { None };
    let (owner, id) = open(&a[1], apply)?;
    let pinned = only
        .filter(|x| x.parse::<u32>().is_ok())
        .map(|x| open(x, false))
        .transpose()?;
    let shared_l3 = a[0] == "watch-l3";
    let chosen = if shared_l3 {
        let group = l3_group(all, &a[2])?;
        eprintln!(
            "owner PID {} reserves shared L3, excluding other matching processes: {}",
            id.pid,
            describe_l3(&group)
        );
        group
    } else {
        select(all, &a[2])?
    };
    let cores: BTreeSet<_> = chosen.iter().map(|c| c.core).collect();
    let reserved: Topo = all
        .iter()
        .filter(|c| cores.contains(&c.core))
        .cloned()
        .collect();
    if reserved.len() == all.len() {
        return Err("leave at least one core".into());
    }
    let dir = Path::new(&a[4]);
    let policy = Policy {
        reserved,
        all,
        hybrid: a[3] == "hybrid",
        shared_l3,
        dir,
        apply,
        owner_handle: owner.0,
    };
    if apply {
        fs::create_dir(dir)?;
        check(
            unsafe { windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(stop), 1) },
            "Ctrl+C",
        )?;
    }
    let _guard = if apply {
        {
            let guard = lock(dir, true)?;
            arm(dir)?;
            Some(guard)
        }
    } else {
        None
    };
    let result = (|| -> R<()> {
        let mut warned = BTreeSet::new();
        let mut first = true;
        loop {
            if STOP.load(Ordering::Relaxed)
                || dir.join("STOP").exists()
                || unsafe { WaitForSingleObject(owner.0, 0) } != WAIT_TIMEOUT
            {
                break;
            }
            policy.change(owner.0, state(owner.0, id.pid)?, true)?;
            if first && shared_l3 {
                eprintln!(
                    "hard = affinity mask; sets preference = not guaranteed. Skipped processes may still use the reserved CPUs."
                );
                first = false;
            }
            let snapshot = processes()?;
            let current: BTreeSet<_> = snapshot.iter().map(|x| x.0).collect();
            warned.retain(|pid| current.contains(pid));
            for (pid, name) in snapshot {
                if STOP.load(Ordering::Relaxed)
                    || unsafe { WaitForSingleObject(owner.0, 0) } != WAIT_TIMEOUT
                {
                    return Ok(());
                }
                if pid == std::process::id()
                    || pid <= 4
                    || pid == id.pid
                    || only.is_some_and(|x| x != &pid.to_string() && !x.eq_ignore_ascii_case(&name))
                {
                    continue;
                }
                let r = (|| -> R<()> {
                    let (h, s) = open(&pid.to_string(), apply)?;
                    if pinned.as_ref().is_some_and(|(_, p)| {
                        p.pid != pid || p.created != s.created || p.image != s.image
                    }) {
                        return Err("only PID reused".into());
                    }
                    if !Path::new(&s.image)
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .eq_ignore_ascii_case(&name)
                    {
                        return Err("image changed".into());
                    }
                    policy.change(h.0, s, false)
                })();
                if r.is_ok() {
                    warned.remove(&pid);
                }
                if let Err(e) = r {
                    if warned.insert(pid) {
                        eprintln!("skip {pid} {name}: {e}")
                    }
                }
            }
            if !apply {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        Ok(())
    })();
    let status = if apply { finish(dir)? } else { 0 };
    result?;
    Ok(status)
}
