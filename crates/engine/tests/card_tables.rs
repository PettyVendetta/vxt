//! The VC-1 and VC-2 stored-patch tables in emulated RAM, checked against the card firmware.
//!
//! Needs the user's V-Synth XT OS package and the card boot snapshots cached for it, which are not
//! in the repository. Each test prints a skip note and passes without:
//! - `VSYNTH_XT_ZIP`: the V-Synth XT OS package (its hash names the snapshots);
//! - `VSYNTH_XT_CACHE`: the cache folder holding the VC-1 and VC-2 boot snapshots of that package.
//!
//! A card whose snapshot is not in the cache is skipped with a note. The tests run the machine
//! headless, without the JIT, so they need a release build: `cargo test --release -p vxt-engine
//! --test card_tables -- --nocapture`. They print only addresses, counts and short patch names.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::too_many_lines,
    reason = "patch numbers below 128, emulated seconds and sample counts are only printed"
)]

use std::path::PathBuf;
use std::sync::OnceLock;

use machine::Machine;
use vxt_engine::CardImage;
use vxt_engine::card_sysex::{self as cs, CARD_PATCHES, Dt1, Model, SysexParser};
use vxt_engine::card_tables::{self as ct, Selected};
use vxt_engine::{cache, setup};

/// CPU cycles per second of emulated time.
const CPU_HZ: u64 = machine::dsp::CPU_HZ;
/// The machine runs in steps of this many cycles (10 ms).
const STEP: u64 = CPU_HZ / 100;

struct Env {
    cache: PathBuf,
    hash: String,
}

/// The cache folder and the package hash, or `None` (with a skip note) without the variables.
fn env() -> Option<&'static Env> {
    static ENV: OnceLock<Option<Env>> = OnceLock::new();
    ENV.get_or_init(|| {
        let (Some(zip), Some(cache)) = (std::env::var_os("VSYNTH_XT_ZIP"), std::env::var_os("VSYNTH_XT_CACHE")) else {
            eprintln!("skipped: set VSYNTH_XT_ZIP and VSYNTH_XT_CACHE to run the card table tests");
            return None;
        };
        let hash = cache::hash_file(&PathBuf::from(zip)).expect("hash package");
        Some(Env { cache: PathBuf::from(cache), hash })
    })
    .as_ref()
}

/// The card's cached boot snapshot, or `None` (with a skip note) when it is not in the cache.
fn boot(model: Model) -> Option<Machine> {
    let env = env()?;
    let path = cache::snapshot_path_for(&env.cache, &env.hash, model.card());
    if !path.is_file() {
        eprintln!("skipped {model:?}: no boot snapshot at {}", path.display());
        return None;
    }
    let mut m = cache::load_snapshot(&path, &env.hash).expect("load the boot snapshot");
    run(&mut m, 0.3);
    Some(m)
}

/// Run `secs` of emulated time, dropping the audio.
fn run(m: &mut Machine, secs: f64) {
    let end = m.cycles + (secs * CPU_HZ as f64) as u64;
    while m.cycles < end {
        m.run_cycles((m.cycles + STEP).min(end));
        m.board.dsp.clear_capture();
    }
}

/// Run `secs` of emulated time and return the stereo output it made.
fn run_audio(m: &mut Machine, secs: f64) -> Vec<[i32; 2]> {
    let end = m.cycles + (secs * CPU_HZ as f64) as u64;
    let mut out = Vec::new();
    while m.cycles < end {
        m.run_cycles((m.cycles + STEP).min(end));
        out.extend(m.board.dsp.drain_capture());
    }
    out
}

/// Switch on the audio path as the engine does for a loaded snapshot, without the JIT.
fn enable_audio(m: &mut Machine) {
    m.board.dsp_enabled = true;
    m.board.irl_sources.clear();
    setup::enable_audio(m, setup::AUDIO_PERIOD_CYCLES);
    m.board.audio_capture.clear();
    m.board.dsp.clear_capture();
}

fn midi(m: &mut Machine, bytes: &[u8]) {
    m.board.soc.serial_rx_push(1, bytes);
}

/// The `DT1`s the card sent since the last call.
fn sysex(m: &mut Machine, parser: &mut SysexParser) -> Vec<Dt1> {
    let bytes = std::mem::take(&mut m.board.soc.sci_out);
    parser.push(&bytes)
}

/// `len` bytes at `addr`, read with an `RQ1`.
fn request(m: &mut Machine, parser: &mut SysexParser, model: Model, addr: u32, len: usize) -> Option<Vec<u8>> {
    let _ = sysex(m, parser);
    midi(m, &cs::rq1(model, addr, len as u32));
    let mut out: Vec<u8> = Vec::new();
    for _ in 0..50 {
        run(m, 0.01);
        for d in sysex(m, parser) {
            if d.model == model && d.addr == addr + out.len() as u32 {
                out.extend(d.data);
            }
        }
        if out.len() >= len {
            out.truncate(len);
            return Some(out);
        }
    }
    None
}

/// The address of image offset `offset` in stored patch `patch` (of the current memory set on the VC-1).
fn stored_address(model: Model, patch: usize, offset: usize) -> u32 {
    match model {
        Model::Vc1 => (2 << 14) + (patch * 448 + offset) as u32,
        Model::Vc2 => (0x20 << 21) + ((patch as u32) << 14) + offset as u32,
    }
}

/// A stored patch read with one `RQ1` per block, as a linear image.
fn stored_image(m: &mut Machine, parser: &mut SysexParser, model: Model, patch: usize) -> CardImage {
    let mut image = CardImage::new(model);
    for b in model.blocks() {
        let data = request(m, parser, model, stored_address(model, patch, b.offset), b.len).expect("stored block");
        image.apply(&Dt1 { model, addr: model.address_of(b.offset), data });
    }
    image
}

/// The temporary area read with [`cs::dump_requests`], as a linear image.
fn temp_image(m: &mut Machine, parser: &mut SysexParser, model: Model) -> CardImage {
    let mut image = CardImage::new(model);
    for (req, b) in cs::dump_requests(model).iter().zip(model.blocks()) {
        let _ = sysex(m, parser);
        midi(m, req);
        let mut got = false;
        for _ in 0..50 {
            run(m, 0.01);
            for d in sysex(m, parser) {
                image.apply(&d);
            }
            if image.bytes_at(b.offset, b.len).is_some() {
                got = true;
                break;
            }
        }
        assert!(got, "{model:?}: no answer for the {} block", b.name);
    }
    image
}

/// The image's bytes, every block in address order (the gaps between VC-2 blocks are left out).
fn image_bytes(image: &CardImage, model: Model) -> Vec<u8> {
    model.blocks().iter().flat_map(|b| image.bytes_at(b.offset, b.len).expect("complete image").to_vec()).collect()
}

/// A name of the card's name length: D-50 codes on the VC-1, ASCII on the VC-2.
fn name_bytes(model: Model, text: &str) -> Vec<u8> {
    match model {
        Model::Vc1 => cs::d50_name_codes::<18>(text).to_vec(),
        Model::Vc2 => format!("{text:<12}").into_bytes()[..12].to_vec(),
    }
}

fn show_name(model: Model, bytes: &[u8]) -> String {
    match model {
        Model::Vc1 => cs::d50_name(bytes),
        Model::Vc2 => cs::vc2_name(bytes),
    }
}

/// The entries of the table that differ between two copies of `xt_ram`'s table range.
fn changed_entries(model: Model, before: &[u8], after: &[u8]) -> Vec<usize> {
    let len = ct::entry_len(model);
    (0..ct::entries(model)).filter(|&e| before[e * len..(e + 1) * len] != after[e * len..(e + 1) * len]).collect()
}

fn table(m: &Machine, model: Model) -> Vec<u8> {
    m.board.xt_ram[ct::table_range(model)].to_vec()
}

#[test]
fn verify_accepts_both_boot_snapshots() {
    for model in [Model::Vc1, Model::Vc2] {
        let Some(mut m) = boot(model) else { continue };
        assert!(ct::verify(&m, model), "{model:?}: the table does not match the factory patch files");
        let other = if model == Model::Vc1 { Model::Vc2 } else { Model::Vc1 };
        assert!(!ct::verify(&m, other), "{model:?}: the {other:?} check passed on the wrong card");
        // One changed byte anywhere in an entry fails the check.
        let at = ct::table_range(model).start + 70 * ct::entry_len(model) + ct::entry_len(model) - 3;
        m.board.xt_ram[at] ^= 0x01;
        assert!(!ct::verify(&m, model), "{model:?}: a changed entry passed the check");
        println!("{model:?}: table {:#x}..{:#x} matches the factory files", ct::table_range(model).start, ct::table_range(model).end);
    }
}

#[test]
fn every_sysex_patch_maps_to_its_entry() {
    for model in [Model::Vc1, Model::Vc2] {
        let Some(mut m) = boot(model) else { continue };
        let mut parser = SysexParser::default();
        for patch in 0..CARD_PATCHES {
            let before = table(&m, model);
            let name = name_bytes(model, &format!("TBL P{patch:02}"));
            midi(&mut m, &cs::dt1(model, model.name_address(patch), &name));
            run(&mut m, 0.1);
            let changed = changed_entries(model, &before, &table(&m, model));
            assert_eq!(changed, [ct::sysex_patch_entry(model, patch)], "{model:?}: stored patch {patch}");
            let back = request(&mut m, &mut parser, model, model.name_address(patch), model.name_len());
            assert_eq!(back.as_deref(), Some(&name[..]), "{model:?}: stored patch {patch} name read back");
        }
        println!("{model:?}: stored patches 0..{CARD_PATCHES} map to entries {}..{}", ct::sysex_patch_entry(model, 0), ct::sysex_patch_entry(model, CARD_PATCHES - 1) + 1);
    }
}

/// On the VC-1, `CC 32` (bank select LSB) then a program change selects a memory set, and `SysEx`
/// stored patches then address that set's entries.
#[test]
fn vc1_sysex_follows_the_memory_set() {
    let model = Model::Vc1;
    let Some(mut m) = boot(model) else { return };
    let mut parser = SysexParser::default();
    let original = request(&mut m, &mut parser, model, model.name_address(3), 18).expect("name");
    midi(&mut m, &[0xB0, 0x20, 1, 0xC0, 0]);
    run(&mut m, 1.0);
    assert_eq!(ct::selected(&m.board.xt_ram, model), Some(Selected { set: 1, patch: 0 }));
    let before = table(&m, model);
    let name = name_bytes(model, "SET TWO P03");
    midi(&mut m, &cs::dt1(model, model.name_address(3), &name));
    run(&mut m, 0.1);
    assert_eq!(changed_entries(model, &before, &table(&m, model)), [CARD_PATCHES + 3]);
    midi(&mut m, &[0xB0, 0x20, 0, 0xC0, 0]);
    run(&mut m, 1.0);
    assert_eq!(ct::selected(&m.board.xt_ram, model), Some(Selected { set: 0, patch: 0 }));
    let back = request(&mut m, &mut parser, model, model.name_address(3), 18).expect("name");
    assert_eq!(back, original, "set I-1's patch 3 is unchanged");
    println!("VC-1: CC 32 = 1 then PC 0 made SysEx stored patch 3 address entry {}", CARD_PATCHES + 3);
}

/// The stored patch a `DT1` changes, and the same bytes written straight into the table, read back
/// and play the same.
///
/// On the VC-2, program changes reach only entries 0 to 63, and `SysEx` writes only entries 64 to
/// 127, so the `DT1`-made entry is compared by readback, and then played from entry 5 on both
/// machines: the machine that took the `DT1`s must play exactly what the other plays. A third
/// machine plays the patch unchanged, to show the change is heard.
#[test]
fn direct_write_equals_dt1() {
    const PATCH: usize = 5;
    const SOURCE: usize = 20;
    for model in [Model::Vc1, Model::Vc2] {
        let (Some(mut a), Some(mut b), Some(mut c)) = (boot(model), boot(model), boot(model)) else { continue };
        let (mut pa, mut pb, mut pc) = (SysexParser::default(), SysexParser::default(), SysexParser::default());
        let entry = ct::sysex_patch_entry(model, PATCH);
        let fresh = table(&a, model);
        for m in [&mut a, &mut b, &mut c] {
            enable_audio(m);
            // Patch 5 is loaded once before it changes, so a kept copy would show.
            midi(m, &[0xC0, PATCH as u8]);
            run(m, 0.5);
            midi(m, &[0xC0, PATCH as u8 + 1]);
            run(m, 0.5);
        }
        // The new patch: stored patch 20's blocks with a name of its own, read on every machine alike.
        let source = stored_image(&mut a, &mut pa, model, SOURCE);
        let _ = stored_image(&mut b, &mut pb, model, SOURCE);
        let _ = stored_image(&mut c, &mut pc, model, SOURCE);
        let name = name_bytes(model, "DIRECT WRITE");
        let name_offset = model.name_address(0) as usize - stored_address(model, 0, 0) as usize;
        for block in model.blocks() {
            let mut data = source.bytes_at(block.offset, block.len).expect("source block").to_vec();
            for (i, &c) in name.iter().enumerate() {
                if let Some(slot) = (name_offset + i).checked_sub(block.offset).and_then(|k| data.get_mut(k)) {
                    *slot = c;
                }
            }
            midi(&mut a, &cs::dt1(model, stored_address(model, PATCH, block.offset), &data));
        }
        run(&mut a, 0.5);
        run(&mut b, 0.5);
        run(&mut c, 0.5);
        assert_eq!(changed_entries(model, &fresh, &table(&a, model)), [entry], "{model:?}: the DT1s changed one entry");
        let bytes = ct::entry(&a.board.xt_ram, model, entry).expect("entry").to_vec();
        assert!(ct::write_entry(&mut b.board.xt_ram, model, entry, &bytes));
        assert!(table(&a, model) == table(&b, model), "{model:?}: tables differ after the direct write");
        let read_a = stored_image(&mut a, &mut pa, model, PATCH);
        let read_b = stored_image(&mut b, &mut pb, model, PATCH);
        let _ = stored_image(&mut c, &mut pc, model, PATCH);
        assert_eq!(image_bytes(&read_a, model), image_bytes(&read_b, model), "{model:?}: stored patch read back differs");
        assert_eq!(read_a.bytes_at(name_offset, name.len()), Some(&name[..]));

        // Play the changed patch on the first two machines, and the unchanged one on the third.
        let play = match model {
            Model::Vc1 => entry,
            Model::Vc2 => {
                for m in [&mut a, &mut b] {
                    assert!(ct::write_entry(&mut m.board.xt_ram, model, PATCH, &bytes));
                }
                PATCH
            }
        };
        let mut takes = Vec::new();
        for (m, p) in [(&mut a, &mut pa), (&mut b, &mut pb), (&mut c, &mut pc)] {
            if model == Model::Vc1 {
                midi(m, &[0xB0, 0x20, 0]);
            }
            midi(m, &[0xC0, play as u8]);
            run(m, 1.0);
            let temp = image_bytes(&temp_image(m, p, model), model);
            run(m, 0.2);
            midi(m, &[0x90, 60, 100]);
            let mut audio = run_audio(m, 1.0);
            midi(m, &[0x80, 60, 0]);
            audio.extend(run_audio(m, 0.2));
            takes.push((temp, audio));
        }
        let (temp_a, audio_a) = &takes[0];
        let (temp_b, audio_b) = &takes[1];
        let (temp_c, audio_c) = &takes[2];
        assert_eq!(temp_a, temp_b, "{model:?}: temporary areas differ");
        assert_eq!(temp_a, &image_bytes(&read_a, model), "{model:?}: the selected patch is not the written one");
        let loud = audio_a.iter().filter(|s| s[0] != 0 || s[1] != 0).count();
        assert!(loud > 0, "{model:?}: the note made no sound");
        assert_eq!(audio_a.len(), audio_b.len(), "{model:?}: audio lengths differ");
        let first_diff = audio_a.iter().zip(audio_b).position(|(x, y)| x != y);
        assert_eq!(first_diff, None, "{model:?}: audio differs from frame {first_diff:?} of {}", audio_a.len());
        assert_ne!(temp_a, temp_c, "{model:?}: the unchanged patch has the same temporary area");
        assert_ne!(audio_a, audio_c, "{model:?}: the unchanged patch sounds the same");
        println!("{model:?}: entry {entry} by DT1 and by direct write read back and play the same ({} frames, {loud} not silent)", audio_a.len());
    }
}

#[test]
fn edit_buffer_and_selection_are_found() {
    for model in [Model::Vc1, Model::Vc2] {
        let Some(mut m) = boot(model) else { continue };
        let mut parser = SysexParser::default();
        midi(&mut m, &[0xC0, 7]);
        run(&mut m, 1.0);
        let name = name_bytes(model, "EDIT BUFFER");
        let name_offset = model.name_address(0) as usize - stored_address(model, 0, 0) as usize;
        midi(&mut m, &cs::dt1(model, model.address_of(name_offset), &name));
        run(&mut m, 0.3);
        let image = temp_image(&mut m, &mut parser, model);
        assert_eq!(image.bytes_at(name_offset, name.len()), Some(&name[..]));
        match ct::edit_buffer_sysex(&m.board.xt_ram, model) {
            Some(bytes) => {
                assert_eq!(bytes.len(), model.image_len());
                let mut from_ram = CardImage::new(model);
                from_ram.apply(&Dt1 { model, addr: model.address_of(0), data: bytes });
                assert_eq!(image_bytes(&from_ram, model), image_bytes(&image, model), "{model:?}: edit buffer in RAM");
                println!("{model:?}: edit buffer found in RAM ({} named {:?})", model.image_len(), show_name(model, &name));
            }
            None => println!("{model:?}: edit buffer not in RAM: the worker's CardImage is used"),
        }
        match ct::selected(&m.board.xt_ram, model) {
            Some(s) => {
                assert_eq!(s, Selected { set: 0, patch: 7 }, "{model:?}: selected patch");
                println!("{model:?}: selected patch found in RAM: set {} patch {}", s.set, s.patch);
            }
            None => println!("{model:?}: selected patch not in RAM: the last program change is used"),
        }
    }
}
