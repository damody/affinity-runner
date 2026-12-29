#[cfg(not(all(windows, target_pointer_width = "64")))]
compile_error!("requires 64-bit Windows");
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::*,
    System::{Diagnostics::ToolHelp::*, JobObjects::*, SystemInformation::*, Threading::*},
};

type R<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
fn check(ok: i32, op: &str) -> R<()> {
    if ok == 0 {
        return Err(format!("{op}: {}", io::Error::last_os_error()).into());
    }
    Ok(())
}
struct Handle(HANDLE);
impl Handle {
    fn new(h: HANDLE, op: &str) -> R<Self> {
        check((!h.is_null() && h != INVALID_HANDLE_VALUE) as i32, op)?;
        Ok(Self(h))
    }
}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}
fn save(path: &Path, data: &impl Serialize) -> R<()> {
    let mut f = fs::File::create_new(path)?;
    f.write_all(&serde_json::to_vec_pretty(data)?)?;
    f.sync_all()?;
    Ok(())
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Cpu {
    cpu: String,
    group: u16,
    logical: u8,
    core: usize,
    l3: Option<usize>,
    numa: u8,
    set: u32,
}
type Topo = Vec<Cpu>;

// Variable-sized WinNT records. Only read the documented x64 prefixes.
fn records(cache: bool) -> R<Vec<Vec<u8>>> {
    let call = |p: *mut u64, n: &mut u32| unsafe {
        if cache {
            GetLogicalProcessorInformationEx(RelationCache, p.cast(), n)
        } else {
            GetSystemCpuSetInformation(p.cast(), *n, n, null_mut(), 0)
        }
    };
    let mut n = 0;
    call(null_mut(), &mut n);
    if n == 0 {
        return Err(io::Error::last_os_error().into());
    }
    let mut buf = vec![0u64; (n as usize).div_ceil(8)];
    check(call(buf.as_mut_ptr(), &mut n), "CPU topology")?;
    let bytes: Vec<_> = buf
        .into_iter()
        .flat_map(u64::to_le_bytes)
        .take(n as usize)
        .collect();
    let mut tail = &bytes[..];
    let mut out = vec![];
    while !tail.is_empty() {
        let at = if cache { 4 } else { 0 };
        let size =
            u32::from_le_bytes(tail.get(at..at + 4).ok_or("short record")?.try_into()?) as usize;
        if size < 8 || size > tail.len() {
            return Err("bad CPU record".into());
        }
        out.push(tail[..size].to_vec());
        tail = &tail[size..];
    }
    Ok(out)
}
fn topology() -> R<Topo> {
    let mut caches = Vec::new();
    for r in records(true)? {
        if r.get(8) != Some(&3) {
            continue;
        }
        let count = u16::from_le_bytes(r.get(38..40).ok_or("short cache")?.try_into()?).max(1);
        let mut keys = BTreeSet::new();
        for i in 0..count as usize {
            let at = 40 + i * 16;
            let a = r.get(at..at + 16).ok_or("short GROUP_AFFINITY")?;
            let mask = u64::from_le_bytes(a[..8].try_into()?);
            for b in 0..64u8 {
                if mask & (1 << b) != 0 {
                    keys.insert((u16::from_le_bytes([a[8], a[9]]), b));
                }
            }
        }
        caches.push(keys);
    }
    caches.sort();
    caches.dedup();
    let mut rows = vec![];
    for r in records(false)? {
        if r[4..8] != [0; 4] {
            continue;
        }
        if r.len() < 20 {
            return Err("short CPU set".into());
        }
        rows.push((
            u16::from_le_bytes([r[12], r[13]]),
            r[14],
            r[15],
            r[17],
            u32::from_le_bytes(r[8..12].try_into()?),
        ));
    }
    rows.sort();
    let mut cores = BTreeMap::new();
    let mut cpus = vec![];
    for (group, logical, index, numa, set) in rows {
        if logical >= 64 {
            return Err("invalid CPU index".into());
        }
        let next = cores.len();
        let core = *cores.entry((group, index)).or_insert(next);
        cpus.push(Cpu {
            cpu: format!("{group}:{logical}"),
            group,
            logical,
            core,
            l3: {
                let mut hits = caches
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.contains(&(group, logical)));
                let first = hits.next().map(|(i, _)| i);
                if hits.next().is_some() { None } else { first }
            },
            numa,
            set,
        });
    }
    if cpus.is_empty() {
        return Err("no CPUs".into());
    }
    Ok(cpus)
}
fn select(all: &[Cpu], spec: &str) -> R<Topo> {
    let (kind, list) = spec
        .split_once('=')
        .ok_or("expected core=0,1 | l3=0 | cpu=0:0,1:3")?;
    let mut ids = BTreeSet::new();
    for item in list.split(',') {
        let found: Vec<_> = all
            .iter()
            .filter(|c| match kind {
                "cpu" => item == c.cpu,
                "core" => item == c.core.to_string(),
                "l3" => c.l3.is_some_and(|v| item == v.to_string()),
                _ => false,
            })
            .collect();
        if found.is_empty() {
            return Err(format!("unknown selector {kind}={item}").into());
        }
        ids.extend(found.iter().map(|c| c.set));
    }
    Ok(all
        .iter()
        .filter(|c| ids.contains(&c.set))
        .cloned()
        .collect())
}
fn l3_group(all: &[Cpu], spec: &str) -> R<Topo> {
    let chosen = select(all, spec)?;
    let id = chosen[0]
        .l3
        .ok_or("Windows did not report shared L3 for this CPU")?;
    if chosen.iter().any(|c| c.l3 != Some(id)) {
        return Err("select one shared L3 group".into());
    }
    let group: Topo = all.iter().filter(|c| c.l3 == Some(id)).cloned().collect();
    let cores: BTreeSet<_> = group.iter().map(|c| c.core).collect();
    if all
        .iter()
        .any(|c| cores.contains(&c.core) && c.l3 != Some(id))
    {
        return Err("inconsistent SMT/L3 topology".into());
    }
    Ok(group)
}
fn describe_l3(group: &[Cpu]) -> Value {
    json!({"l3":group[0].l3,"cores":group.iter().map(|c|c.core).collect::<BTreeSet<_>>(),
 "numa":group.iter().map(|c|c.numa).collect::<BTreeSet<_>>(),
 "cpus":group.iter().map(|c|&c.cpu).collect::<Vec<_>>(),
 "group_masks_hex":masks(group).into_iter().map(|(g,m)|(g,format!("{m:016x}"))).collect::<BTreeMap<_,_>>()})
}
fn masks(cpus: &[Cpu]) -> BTreeMap<u16, usize> {
    let mut m = BTreeMap::new();
    for c in cpus {
        *m.entry(c.group).or_default() |= 1usize << c.logical;
    }
    m
}
mod attach;
mod schedule;
fn main() -> std::process::ExitCode {
    match cli() {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("affinity-runner: {e}");
            std::process::ExitCode::from(2)
        }
    }
}
fn cli() -> R<i32> {
    let args: Vec<_> = env::args().skip(1).collect();
    if args.is_empty() || args == ["--help"] {
        println!(
            "affinity-runner list-l3 | list | show PID|name.exe | plan PID|name.exe hard|sets SELECT PLAN.json | apply PLAN.json BACKUP.json | restore BACKUP.json [--apply]\nrun SELECT OUT [--cwd DIR] [--timeout-ms MS] -- EXE [ARGS...]\nbatch JOBS.json OUT\ndry-run run ... | dry-run batch JOBS.json OUT\nwatch-l3 PID|name.exe l3=N|core=N|cpu=G:N hard|hybrid DIR [--only PID|name.exe] [--apply]\nwatch PID|name.exe SELECT hard|hybrid DIR [--only PID|name.exe] [--apply] | recover DIR --apply\nSELECT: core=0,1 | l3=0 | cpu=0:2,1:4"
        );
        return Ok(0);
    }
    let all = topology()?;
    match args[0].as_str() {
        "list" if args.len() == 1 => {
            println!("CPU\tCORE(SMT siblings share ID)\tL3\tNUMA\tCPU_SET");
            for c in all {
                println!(
                    "{}\t{}\t{}\t{}\t{}",
                    c.cpu,
                    c.core,
                    c.l3.map_or("-".into(), |x| x.to_string()),
                    c.numa,
                    c.set
                )
            }
            Ok(0)
        }
        "list-l3" if args.len() == 1 => {
            let ids = all.iter().filter_map(|c| c.l3).collect::<BTreeSet<_>>();
            if ids.is_empty() {
                return Err("no unambiguous L3 topology".into());
            }
            for id in ids {
                println!("{}", describe_l3(&l3_group(&all, &format!("l3={id}"))?))
            }
            if all.iter().any(|c| c.l3.is_none()) {
                eprintln!("Warning: unknown L3 membership for some CPUs")
            }
            Ok(0)
        }
        "watch-l3" | "watch" | "recover" => attach::watch(&args, &all),
        "dry-run" if args.len() > 1 => schedule::run(&args, &all),
        "run" | "batch" => schedule::run(&args, &all),
        _ => attach::run(&args, &all),
    }
}
