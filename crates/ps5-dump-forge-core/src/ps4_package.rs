//! A PS4 game into a `.pkg`: the vendored `ps4_pkg_write` (a PS4 fake package, as LibOrbisPkg
//! writes one) instead of the PS5 builder, read back through the vendored PS4 reader, published.
//!
//! Why a package at all: the console registers a PS4 game's trophies from the package's
//! `trophy/trophyNN.trp` entries. The same game run from a folder or an image starts, but the
//! console reports "Trophy registration failed" (0x80551618) at every start. Fake-installed from
//! this package (Kraken Mount), the trophies register: measured on a PS5 Slim with a dumped PS4
//! game, its trophy set created on first start.
//!
//! The package is stored (no compression): about the game's size. Only a game (CATEGORY `gd`);
//! the writer refuses an update or an add-on in words.
use anyhow::{Context, anyhow, bail};
use ps5upload_fpkg::Error;
use ps5upload_fpkg::ps4_pkg_write::{self, Options, Step};
use ps5upload_fpkg::ps4_trophy::{self, TrophyFiles};
use ps5upload_fpkg::source::{self, SourceTree};

use crate::convert::SourceStamp;
use crate::finalize::{Part, part_path};
use crate::jobs::Ctx;
use crate::preflight;
use crate::{ConvertRequest, JobReport, VerifyMode, VerifySummary};

/// The stages of a PS4 package job (the PS5 builder's check, plan and compress don't run).
pub(crate) const STAGES: [&str; 5] = ["scan", "preflight", "write", "verify", "finalize"];

/// Shown on every PS4 package job.
pub(crate) const CONSOLE: &str = "console: a PS4 fake package; fake-installed (Kraken Mount) or \
     installed, the game's trophies register, which they don't from a folder or an image";

const MIB: u64 = 1024 * 1024;

/// Whether `tree` is a PS4 title. A `sce_sys/param.json` with a title id decides: a PS4 image of
/// ours carries one naming the `CUSA` id, and a PS5 game keeps a generated `param.sfo` whose
/// content id may be stale, so that file must not turn a PS5 game into a PS4 package. Without
/// a usable `param.json`, its `sce_sys/param.sfo` names a `CUSA` content id.
pub(crate) fn is_ps4(tree: &mut dyn SourceTree) -> bool {
    let json = tree
        .files()
        .iter()
        .find(|f| f.path.eq_ignore_ascii_case("sce_sys/param.json"))
        .map(|f| f.path.clone());
    if let Some(path) = json
        && let Ok(bytes) = source::read_small(tree, &path, source::MAX_PARAM_BYTES)
        && let Some(id) = preflight::parse_param(&bytes).title_id
    {
        return id.starts_with("CUSA");
    }
    let Some(path) = tree
        .files()
        .iter()
        .find(|f| f.path.eq_ignore_ascii_case("sce_sys/param.sfo"))
        .map(|f| f.path.clone())
    else {
        return false;
    };
    let Ok(bytes) = source::read_small(tree, &path, source::MAX_PARAM_BYTES) else {
        return false;
    };
    crate::dlc::sfo_content_id(&bytes)
        .and_then(|cid| preflight::title_from_content_id(&cid))
        .is_some_and(|id| id.starts_with("CUSA"))
}

/// What a PS4 package job takes: the options of the PS5 builder and its packs don't apply.
fn option_findings(req: &ConvertRequest) -> Vec<String> {
    let mut out = Vec::new();
    if req.lz4.is_some() || req.zstd_pack || req.zstd_unpack {
        out.push("a PS4 package takes no LZ4 or zstd option".to_string());
    }
    if req.restore_metadata || req.remove_backport || req.strip_dlc_emu {
        out.push("a PS4 package takes no metadata, backport or DLC option".to_string());
    }
    if !req.leave_out.is_empty() {
        out.push("a PS4 package keeps every language".to_string());
    }
    if req.patch_base.is_some() {
        out.push("a PS4 package is built from a game alone, not a patch over it".to_string());
    }
    out
}

/// The vendored error as the job reports it (a stop asked for is `cancelled`).
fn ps4(what: &'static str) -> impl Fn(Error) -> anyhow::Error {
    move |e| match e {
        Error::Cancelled => anyhow!("cancelled"),
        e => anyhow::Error::new(e).context(what),
    }
}

/// Builds `tree`'s PS4 package into `req.output`'s `.part`, reads it back and publishes it once
/// `stamp` holds.
pub(crate) fn run(
    req: &ConvertRequest,
    ctx: &Ctx,
    mut tree: Box<dyn SourceTree>,
    stamp: &SourceStamp,
) -> anyhow::Result<JobReport> {
    ctx.stages(&STAGES);
    ctx.log("PS4 game: building a PS4 fake package (the trophies need one)");
    ctx.log(CONSOLE);
    ctx.progress("scan", 1, 1);
    ctx.check()?;

    ctx.progress("preflight", 0, 1);
    let mut findings = option_findings(req);
    if crate::remote::is_remote(&req.output) {
        findings
            .push("a PS4 package is written on this console only, not on another device".into());
    }
    if let Some(why) = ps4_pkg_write::refusal(tree.as_mut()) {
        findings.push(why);
    }
    match ps4_trophy::check(tree.as_mut()) {
        TrophyFiles::Match => {}
        TrophyFiles::Extra(path) => ctx.log(format!(
            "trophy: {path} is a copy the dump added, which the game doesn't list: left out"
        )),
        TrophyFiles::Mismatch(words) => ctx.log(format!("trophy [warning] {words}")),
    }
    if !tree
        .files()
        .iter()
        .any(|f| ps5upload_fpkg::ps4_merge::is_trophy_file(&f.path))
    {
        ctx.log("trophy: the game has no sce_sys/trophy/trophyNN.trp, so nothing to register");
    }
    let file_bytes = tree
        .files()
        .iter()
        .fold(0u64, |sum, f| sum.saturating_add(f.size));
    let out = preflight::output_path(&req.output)?;
    // As the PS5 builder: an output that exists, a wrong extension, one inside the source or in
    // an installed game is refused before any byte is written.
    findings.extend(preflight::output(&req.source, &out, req.format));
    let dir = out.parent().expect("output_path gives a parent");
    // Stored: the game's bytes, the image's metadata and the container; 2% and 64 MiB cover them.
    let size = file_bytes
        .saturating_add(file_bytes / 50)
        .saturating_add(64 * MIB);
    #[cfg(target_os = "freebsd")]
    ctx.watch(dir);
    let checked = preflight::destination(dir, size, size, ctx.cancel);
    for note in checked.notes {
        ctx.log(note);
    }
    findings.extend(checked.findings);
    if !findings.is_empty() {
        bail!("preflight failed:\n  {}", findings.join("\n  "));
    }
    #[cfg(target_os = "freebsd")]
    let Some(dest) = checked.dest else {
        bail!("the destination was not probed");
    };
    ctx.progress("preflight", 1, 1);
    ctx.check()?;

    // Write: the files into the image, then the image hashed; verify: every byte read back.
    ctx.expect_rest(file_bytes.saturating_mul(3));
    #[cfg_attr(not(target_os = "freebsd"), allow(unused_mut))]
    let (mut part, mut file) = Part::create_file(&part_path(&out, ctx.job))?;
    #[cfg(target_os = "freebsd")]
    part.set_dest(&dest);
    ctx.progress("write", 0, 1);
    // One bar for both steps, so it never goes back: the files (`w` bytes) are its first half, the
    // image's hash, scaled to `w`, its second.
    let first = std::cell::Cell::new(0u64);
    let hashing = std::cell::Cell::new(false);
    let written = ps4_pkg_write::write(
        tree.as_mut(),
        &mut file,
        &Options::default(),
        &mut |step, done, total| {
            if first.get() == 0 {
                first.set(total.max(1));
            }
            let w = first.get();
            let at = match step {
                Step::Write => done.min(w),
                Step::Hash => {
                    if !hashing.replace(true) {
                        ctx.log("package: hashing the image for the container's digests");
                    }
                    let scaled = u128::from(done) * u128::from(w) / u128::from(total.max(1));
                    w.saturating_add(u64::try_from(scaled).unwrap_or(w).min(w))
                }
            };
            ctx.progress("write", at, w.saturating_mul(2));
        },
        ctx.cancel,
    )
    .map_err(ps4("writing the PS4 package"))?;
    file.sync_all().context("syncing the package")?;
    drop(file);
    ctx.check()?;
    ctx.log(format!(
        "package: content id {}, {} bytes, licence {}, keystone {}",
        written.content_id,
        written.size,
        if written.made_licence {
            "made (debug)"
        } else {
            "kept"
        },
        if written.made_keystone {
            "made"
        } else {
            "kept"
        },
    ));

    ctx.expect_rest(written.size);
    ctx.progress("verify", 0, 1);
    ps4_pkg_write::read_back(
        part.path(),
        &written,
        &mut |done, total| ctx.progress("verify", done, total),
        ctx.cancel,
    )
    .map_err(ps4("reading the PS4 package back"))?;
    let mut checks = vec![
        format!(
            "ps4 package: {} bytes, content id {}",
            written.size, written.content_id
        ),
        format!(
            "read back: {} files and {} empty folders the same, every byte",
            written.files.len(),
            written.empty_dirs.len()
        ),
    ];
    if let Some(trophy) = written
        .files
        .iter()
        .find(|f| ps5upload_fpkg::ps4_merge::is_trophy_file(&f.path))
    {
        checks.push(format!("trophy entry: {}", trophy.path));
    }
    checks.push(CONSOLE.to_string());
    for line in &checks {
        ctx.log(format!("check: {line}"));
    }

    ctx.expect_rest(0);
    ctx.progress("finalize", 0, 1);
    ctx.check()?;
    stamp.check()?;
    part.publish(&out)?;
    checks.push(format!("published {}", out.display()));
    ctx.progress("finalize", 1, 1);
    let files: u64 = written.files.len() as u64;
    Ok(JobReport {
        output: out,
        bytes: written.size,
        files,
        checks,
        verify: VerifySummary {
            mode: VerifyMode::Full,
            checked_bytes: written.size,
            total_bytes: written.size,
            samples: 0,
            seed: 0,
        },
        source_bytes: file_bytes,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ps5upload_fpkg::source::FolderSource;

    /// A `param.sfo` with these UTF-8 entries (the layout `dlc::from_sfo` reads).
    fn sfo(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut keys = Vec::new();
        let mut data = Vec::new();
        let mut index = Vec::new();
        for (k, v) in entries {
            let key_at = keys.len() as u16;
            keys.extend_from_slice(k.as_bytes());
            keys.push(0);
            let data_at = data.len() as u32;
            data.extend_from_slice(v.as_bytes());
            data.push(0);
            let len = v.len() as u32 + 1;
            index.extend_from_slice(&key_at.to_le_bytes());
            index.extend_from_slice(&0x0204u16.to_le_bytes());
            index.extend_from_slice(&len.to_le_bytes());
            index.extend_from_slice(&len.to_le_bytes());
            index.extend_from_slice(&data_at.to_le_bytes());
        }
        let keys_at = 0x14 + index.len();
        let data_at = keys_at + keys.len();
        let mut out = b"\0PSF".to_vec();
        out.extend_from_slice(&0x0101u32.to_le_bytes());
        out.extend_from_slice(&(keys_at as u32).to_le_bytes());
        out.extend_from_slice(&(data_at as u32).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        out.extend(index);
        out.extend(keys);
        out.extend(data);
        out
    }

    fn folder(name: &str, files: &[(&str, Vec<u8>)]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("forge-ps4-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (path, bytes) in files {
            let p = dir.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, bytes).unwrap();
        }
        dir
    }

    #[test]
    fn a_cusa_param_sfo_is_ps4_and_a_ps5_game_is_not() {
        let ps4 = folder(
            "ps4",
            &[
                ("eboot.bin", vec![0; 16]),
                (
                    "sce_sys/param.sfo",
                    sfo(&[
                        ("CATEGORY", "gd"),
                        ("CONTENT_ID", "EP0000-CUSA00000_00-AAAAAAAAAAAAAAAA"),
                    ]),
                ),
                // An image of ours carries a param.json beside it: still PS4.
                (
                    "sce_sys/param.json",
                    b"{\"titleId\":\"CUSA00000\"}".to_vec(),
                ),
            ],
        );
        let ps5 = folder(
            "ps5",
            &[
                ("eboot.bin", vec![0; 16]),
                (
                    "sce_sys/param.json",
                    b"{\"titleId\":\"PPSA00000\"}".to_vec(),
                ),
            ],
        );
        let odd = folder(
            "odd",
            &[(
                "sce_sys/param.sfo",
                sfo(&[("CONTENT_ID", "EP0000-PPSA00000_00-AAAAAAAAAAAAAAAA")]),
            )],
        );
        // A PS5 game whose generated param.sfo still names a PS4 content id: its param.json decides.
        let stale = folder(
            "stale",
            &[
                ("eboot.bin", vec![0; 16]),
                (
                    "sce_sys/param.json",
                    b"{\"titleId\":\"PPSA00000\"}".to_vec(),
                ),
                (
                    "sce_sys/param.sfo",
                    sfo(&[
                        ("CATEGORY", "gd"),
                        ("CONTENT_ID", "EP0000-CUSA00000_00-AAAAAAAAAAAAAAAA"),
                    ]),
                ),
            ],
        );
        assert!(is_ps4(&mut FolderSource::open(&ps4).unwrap()));
        assert!(!is_ps4(&mut FolderSource::open(&ps5).unwrap()));
        assert!(!is_ps4(&mut FolderSource::open(&odd).unwrap()));
        assert!(!is_ps4(&mut FolderSource::open(&stale).unwrap()));
        for d in [ps4, ps5, odd, stale] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn a_trophy_file_in_upper_case_still_becomes_the_trophy_entry() {
        let mut trp = b"\xDC\xA2\x4D\x00".to_vec();
        trp.resize(4096, 7);
        let game = folder(
            "trophycase",
            &[
                ("eboot.bin", vec![1; 4096]),
                (
                    "sce_sys/param.sfo",
                    sfo(&[
                        ("CATEGORY", "gd"),
                        ("CONTENT_ID", "EP0000-CUSA00000_00-AAAAAAAAAAAAAAAA"),
                        ("TITLE", "Test"),
                        ("TITLE_ID", "CUSA00000"),
                    ]),
                ),
                ("sce_sys/TROPHY/TROPHY00.TRP", trp),
            ],
        );
        let out_path = game.with_extension("pkg");
        let mut out = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&out_path)
            .unwrap();
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let written = ps4_pkg_write::write(
            &mut FolderSource::open(&game).unwrap(),
            &mut out,
            &Options::default(),
            &mut |_, _, _| {},
            &cancel,
        )
        .unwrap();
        drop(out);
        assert!(
            written
                .files
                .iter()
                .any(|f| f.path == "sce_sys/trophy/trophy00.trp"),
            "{:?}",
            written.files.iter().map(|f| &f.path).collect::<Vec<_>>()
        );
        ps4_pkg_write::read_back(&out_path, &written, &mut |_, _| {}, &cancel).unwrap();
        let cnt = ps5upload_fpkg::cnt::Cnt::from_bytes(std::fs::read(&out_path).unwrap()).unwrap();
        assert!(cnt.entry(0x1400).is_some(), "no trophy entry");
        let _ = std::fs::remove_dir_all(&game);
        let _ = std::fs::remove_file(&out_path);
    }

    #[test]
    fn an_update_is_refused_without_offering_a_merge() {
        let update = folder(
            "update",
            &[(
                "sce_sys/param.sfo",
                sfo(&[
                    ("CATEGORY", "gp"),
                    ("CONTENT_ID", "EP0000-CUSA00000_00-AAAAAAAAAAAAAAAA"),
                ]),
            )],
        );
        let why = ps4_pkg_write::refusal(&mut FolderSource::open(&update).unwrap()).unwrap();
        assert!(why.contains("CATEGORY gp"), "{why}");
        assert!(!why.contains("merge"), "{why}");
        let _ = std::fs::remove_dir_all(update);
    }

    #[test]
    fn the_ps5_builders_options_are_refused() {
        let mut req: ConvertRequest = serde_json::from_value(serde_json::json!({
            "source": "/data/game", "format": "pkg", "output": "/data/game.pkg"
        }))
        .unwrap();
        assert!(option_findings(&req).is_empty());
        req.zstd_pack = true;
        assert_eq!(option_findings(&req).len(), 1);
        req.zstd_pack = false;
        req.leave_out = vec!["fr".into()];
        assert_eq!(option_findings(&req).len(), 1);
        req.leave_out.clear();
        assert!(option_findings(&req).is_empty());
    }
}
