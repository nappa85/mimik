//! The launcher's GPU path without a GPU: the flag vector, the check at the real start, the
//! offload line, discovery over fake sysfs trees with the sandbox forced unusable, and the
//! levels the GPU path refuses. The live GPU checks are `live_tests.rs` (`live_gpu_*`, run
//! only by `tools/assist_gpu_live.py`).
use super::super::device::tests::Tree;
use super::*;

fn settings(dir: &std::path::Path, device: Choice, roots: Roots) -> Settings {
    Settings {
        data_dir: dir.join("data"),
        models_dir: dir.join("models"),
        runtime_dir: dir.join("runtime"),
        model: "m.gguf".into(),
        model_sha256: "0".repeat(64),
        alias: "m".into(),
        threads: 3,
        ctx_size: 256,
        runner: RunnerCommand::mimik().unwrap(),
        inner: InnerCommand::mimik().unwrap(),
        device,
        roots,
    }
}

fn listed(name: &str, description: &str) -> Listed {
    Listed {
        name: name.into(),
        description: description.into(),
        total_mib: 8176,
        free_mib: 8000,
    }
}

const RX6650: &str = "AMD Radeon RX 6650 XT (RADV NAVI23)";

#[test]
fn thinking_is_off_for_every_model_including_the_qwen_default() {
    let dir = tempfile::tempdir().unwrap();
    let real = Real::new(settings(dir.path(), Choice::Auto, Roots::default()));
    let vector =
        |real: &Real, device| real.server_args("/m.gguf", "/s.sock", None, "/token", device);
    let granite = vector(&real, Some("Vulkan0"));
    *real.chosen.lock().unwrap() = Chosen {
        name: "Qwen3.5-9B-Q4_K_M.gguf".into(),
        sha256: crate::assistant::GPU_DEFAULT_MODEL_SHA256.into(),
        alias: "qwen3.5-9b-q4_k_m".into(),
    };
    for args in [vector(&real, Some("Vulkan0")), vector(&real, None)] {
        assert!(
            args.windows(2).any(|w| w == ["--reasoning", "off"]),
            "{args:?}"
        );
    }
    // Only the alias and the model-sized cache differ from the Granite vector: no per-model
    // flag exists.
    let qwen = vector(&real, Some("Vulkan0"));
    let differing: Vec<_> = granite
        .iter()
        .zip(&qwen)
        .enumerate()
        .filter(|(_, (a, b))| a != b)
        .map(|(at, _)| granite[at - 1].as_str())
        .collect();
    assert_eq!(
        differing,
        ["--alias", "--cache-ram"],
        "{granite:?} {qwen:?}"
    );
}

#[test]
fn the_gpu_flag_vector_offloads_every_layer_on_the_listed_device_and_the_cpu_names_none() {
    let dir = tempfile::tempdir().unwrap();
    let real = Real::new(settings(dir.path(), Choice::Auto, Roots::default()));
    let gpu = real.server_args(
        "/models/model.gguf",
        "/run/llama/llama.sock",
        None,
        "/run/token",
        Some("Vulkan0"),
    );
    let pairs: Vec<(&str, &str)> = gpu
        .windows(2)
        .map(|w| (w[0].as_str(), w[1].as_str()))
        .collect();
    // More than any model's layer count: with no size cap, a model past 99 layers would
    // otherwise always fail the "offloaded N of N" check.
    assert!(pairs.contains(&("--n-gpu-layers", "999")));
    assert!(pairs.contains(&("--device", "Vulkan0")));
    // The pinned build prints `offloaded N/M layers to GPU` only from verbosity 4 on (checked
    // on the real build, 2026-10-23); the drain keeps no line of it.
    assert!(pairs.contains(&("--verbosity", "4")));
    assert!(pairs.contains(&("--fit", "off")));
    assert!(pairs.contains(&("--threads", "3")));
    let cpu = real.server_args(
        "/models/model.gguf",
        "/run/llama/llama.sock",
        None,
        "/run/token",
        None,
    );
    assert!(cpu.windows(2).any(|w| w == ["--n-gpu-layers", "0"]));
    assert!(
        !cpu.iter()
            .any(|arg| arg == "--device" || arg == "--verbosity")
    );
    // The rest of the vector is the same on both paths.
    let strip = |args: &[String]| -> Vec<String> {
        let mut out = Vec::new();
        let mut skip = 0;
        for arg in args {
            if skip > 0 {
                skip -= 1;
                continue;
            }
            if arg == "--n-gpu-layers"
                || arg == "--device"
                || arg == "--verbosity"
                || arg == "--cache-ram"
            {
                skip = 1;
                continue;
            }
            out.push(arg.clone());
        }
        out
    };
    assert_eq!(strip(&gpu), strip(&cpu));
}

#[test]
fn the_real_start_takes_the_name_from_the_new_listing_and_refuses_a_changed_gpu() {
    let recorded = listed("Vulkan1", RX6650);
    // Enumeration order changed: the same card is now Vulkan0 in its sandbox.
    assert_eq!(
        check_relisted(&recorded, &[listed("Vulkan0", RX6650)]).unwrap(),
        "Vulkan0"
    );
    // Software ICDs are still excluded first.
    assert_eq!(
        check_relisted(
            &recorded,
            &[
                listed("Vulkan0", "llvmpipe (LLVM 19.1.7, 256 bits)"),
                listed("Vulkan1", RX6650)
            ]
        )
        .unwrap(),
        "Vulkan1"
    );
    // Another GPU, none, or two: a GPU failure.
    assert!(
        check_relisted(
            &recorded,
            &[listed("Vulkan0", "AMD Radeon RX 7600 (RADV NAVI33)")]
        )
        .unwrap_err()
        .contains("changed")
    );
    assert!(check_relisted(&recorded, &[]).is_err());
    assert!(
        check_relisted(
            &recorded,
            &[listed("Vulkan0", RX6650), listed("Vulkan1", RX6650)]
        )
        .is_err()
    );
}

#[test]
fn the_gpu_path_needs_every_layer_on_the_gpu() {
    assert_eq!(offload_verdict(Some((41, 41)), false), Some(Ok(())));
    assert!(
        offload_verdict(Some((30, 41)), false)
            .unwrap()
            .unwrap_err()
            .contains("only 30 of 41")
    );
    assert!(offload_verdict(Some((0, 0)), false).unwrap().is_err());
    assert!(offload_verdict(Some((41, 41)), true).unwrap().is_err());
    assert!(offload_verdict(None, true).unwrap().is_err());
    assert_eq!(offload_verdict(None, false), None);
}

#[test]
fn the_cpu_choice_lists_no_device() {
    let dir = tempfile::tempdir().unwrap();
    let tree = Tree::new(&[("0000:0c:00.0", 128, Some(8 << 30))]);
    let real = Arc::new(Real::new(settings(dir.path(), Choice::Cpu, tree.roots())));
    let ticket = real.work().enter();
    assert!(
        real.discover(&ticket)
            .unwrap_err()
            .contains("--assistant-device cpu")
    );
    assert_eq!(real.held().device_notes, Vec::<String>::new());
    assert!(real.held().gpu.is_none());
    assert_eq!(real.probes.load(Ordering::SeqCst), 1, "nothing was spawned");
}

#[test]
fn discovery_names_each_render_node_it_could_not_list() {
    let dir = tempfile::tempdir().unwrap();
    let tree = Tree::new(&[
        ("0000:0c:00.0", 128, Some(8 << 30)),
        ("0000:0d:00.0", 129, Some(8 << 30)),
    ]);
    let settings = settings(dir.path(), Choice::Auto, tree.roots());
    NO_SANDBOX
        .lock()
        .unwrap()
        .push(settings.runtime_dir.clone());
    let real = Arc::new(Real::new(settings));
    let ticket = real.work().enter();
    let why = real.discover(&ticket).unwrap_err();
    assert!(why.contains("0000:0c:00.0 (renderD128)"), "{why}");
    assert!(why.contains("0000:0d:00.0 (renderD129)"), "{why}");
    assert!(
        why.contains("unprivileged user namespaces are disabled"),
        "{why}"
    );
    assert_eq!(real.held().device_notes.len(), 2);
    assert!(real.held().gpu.is_none());
}

#[test]
fn a_chosen_pci_address_without_a_render_node_is_no_gpu() {
    let dir = tempfile::tempdir().unwrap();
    let tree = Tree::new(&[("0000:0c:00.0", 128, None)]);
    let real = Arc::new(Real::new(settings(
        dir.path(),
        Choice::Pci("0000:0e:00.0".into()),
        tree.roots(),
    )));
    let ticket = real.work().enter();
    assert_eq!(
        real.discover(&ticket).unwrap_err(),
        "no render node of a PCI GPU was found"
    );
}

#[tokio::test]
async fn the_gpu_path_is_started_at_level_1_only() {
    let dir = tempfile::tempdir().unwrap();
    let launch = Launch(Arc::new(
        Real::new(settings(dir.path(), Choice::Auto, Roots::default())).allowing_unconfined(),
    ));
    assert!(matches!(
        launch.start_real(1, Level::Unconfined, Path::Gpu).await,
        Err(Fail::Sandbox(why)) if why.contains("only at level 1")
    ));
}

const GOOD_LISTING: &str = "Available devices:\n  Vulkan0: AMD Radeon RX 6650 XT (RADV NAVI23) (8176 MiB, 7912 MiB free)\n";

fn exits(success: bool) -> impl FnMut() -> Option<Result<(), String>> {
    move || {
        Some(if success {
            Ok(())
        } else {
            Err("exit code 1".into())
        })
    }
}

#[test]
fn a_listing_is_whole_output_of_a_process_that_exited_well() {
    let ticket = Work::new().enter();
    let text = collect_listing(
        std::io::Cursor::new(GOOD_LISTING),
        None::<std::io::Empty>,
        "node",
        exits(true),
        Duration::from_secs(5),
        &ticket,
    )
    .unwrap();
    assert_eq!(text, GOOD_LISTING);
}

#[test]
fn a_listing_longer_than_the_bound_is_refused_even_cut_at_a_line_boundary() {
    let ticket = Work::new().enter();
    // Valid device lines that continue past the bound: the bound cuts at a line end, so what
    // is read still parses; only the length says it was cut.
    let line = "  Vulkan0: AMD Radeon RX 6650 XT (RADV NAVI23) (8176 MiB, 7912 MiB free)\n";
    let mut output = String::from("Available devices:\n");
    while (output.len() as u64) < LIST_BYTES + 2 * line.len() as u64 {
        output.push_str(line);
    }
    let error = collect_listing(
        std::io::Cursor::new(output),
        None::<std::io::Empty>,
        "node",
        exits(true),
        Duration::from_secs(5),
        &ticket,
    )
    .unwrap_err();
    assert!(error.contains("longer than"), "{error}");
}

#[test]
fn a_listing_that_cannot_be_read_to_its_end_is_refused() {
    struct Broken(bool);
    impl Read for Broken {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if self.0 {
                return Err(std::io::Error::other("reset"));
            }
            self.0 = true;
            let bytes = &GOOD_LISTING.as_bytes()[..buffer.len().min(GOOD_LISTING.len())];
            buffer[..bytes.len()].copy_from_slice(bytes);
            Ok(bytes.len())
        }
    }
    let ticket = Work::new().enter();
    let error = collect_listing(
        Broken(false),
        None::<std::io::Empty>,
        "node",
        exits(true),
        Duration::from_secs(5),
        &ticket,
    )
    .unwrap_err();
    assert!(error.contains("could not be read"), "{error}");
}

#[test]
fn a_listing_from_a_process_that_failed_is_refused() {
    let ticket = Work::new().enter();
    let error = collect_listing(
        std::io::Cursor::new(GOOD_LISTING),
        None::<std::io::Empty>,
        "node",
        exits(false),
        Duration::from_secs(5),
        &ticket,
    )
    .unwrap_err();
    assert!(error.contains("process failed (exit code 1)"), "{error}");
}

#[test]
fn a_process_that_closes_its_output_but_stays_alive_is_refused_at_the_deadline() {
    let ticket = Work::new().enter();
    let started = std::time::Instant::now();
    let error = collect_listing(
        std::io::Cursor::new(GOOD_LISTING),
        None::<std::io::Empty>,
        "node",
        || None,
        Duration::from_millis(300),
        &ticket,
    )
    .unwrap_err();
    assert!(error.contains("did not exit"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_cancel_ends_the_wait_for_the_listing_process() {
    let work = Work::new();
    let ticket = work.enter();
    work.cancel();
    let error = collect_listing(
        std::io::Cursor::new(GOOD_LISTING),
        None::<std::io::Empty>,
        "node",
        || None,
        Duration::from_secs(60),
        &ticket,
    )
    .unwrap_err();
    assert_eq!(error, "cancelled");
}

#[test]
fn a_listing_whose_error_output_stays_open_is_not_over_at_the_deadline() {
    // A reader that never ends (a descendant holding stderr open).
    struct Open;
    impl Read for Open {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            std::thread::sleep(Duration::from_millis(10));
            Ok(1)
        }
    }
    let ticket = Work::new().enter();
    let error = collect_listing(
        std::io::Cursor::new(GOOD_LISTING),
        Some(Open),
        "node",
        exits(true),
        Duration::from_millis(300),
        &ticket,
    )
    .unwrap_err();
    assert!(error.contains("error output did not end"), "{error}");
}

/// Both paths get `--cache-ram` for two entries of a whole context, sized per model, and
/// `--ctx-checkpoints` with the cap.
#[test]
fn both_paths_get_a_sized_prompt_cache_and_a_checkpoint_cap() {
    use crate::assistant::model::{DEFAULT_MODEL_SHA256, GPU_DEFAULT_MODEL_SHA256};
    let dir = tempfile::tempdir().unwrap();
    let real = Real::new(settings(dir.path(), Choice::Auto, Roots::default()));
    let value = |flag: &str, device| {
        let args = real.server_args("/m.gguf", "/s.sock", None, "/token", device);
        let at = args.iter().position(|a| a == flag).unwrap();
        args[at + 1].clone()
    };
    // An unmeasured file (the test settings' 256-token context): the conservative fallback,
    // 80 KiB per token at least plus 5 states of 1/64 of the file.
    real.set_model_size(2_000_000_000);
    let unmeasured = value("--cache-ram", None);
    assert!(unmeasured.parse::<u32>().unwrap() > 41);
    assert_eq!(value("--cache-ram", Some("Vulkan0")), unmeasured);
    for device in [None, Some("Vulkan0")] {
        assert_eq!(value("--ctx-checkpoints", device), "4");
    }
    // The shipped models by their pinned SHA-256: Granite has no recurrent state, Qwen 5 x 50.25.
    let choose = |sha: &str| {
        let mut chosen = real.chosen.lock().unwrap();
        chosen.sha256 = sha.to_owned();
    };
    choose(DEFAULT_MODEL_SHA256);
    real.set_model_size(2_244_011_552);
    // 2 x 256 tokens x 80 KiB = 40 MiB.
    assert_eq!(value("--cache-ram", None), "40");
    choose(GPU_DEFAULT_MODEL_SHA256);
    real.set_model_size(5_680_522_464);
    // 2 x (256 x 32 KiB + 5 x 51,456 KiB) = 2 x (8 + 251.25) MiB = 518.5, rounded up.
    assert_eq!(value("--cache-ram", None), "519");
    assert_eq!(value("--cache-ram", Some("Vulkan0")), "519");
    // For the real context size the formula gives the measured shipped figures.
    assert_eq!(
        cache_ram_mib(8192, DEFAULT_MODEL_SHA256, 2_244_011_552),
        1280
    );
    assert_eq!(
        cache_ram_mib(8192, GPU_DEFAULT_MODEL_SHA256, 5_680_522_464),
        1015
    );
    // Another file is unmeasured: never below the measured minimum, growing with the file.
    assert!(cache_ram_mib(8192, "", 0) >= 1280);
    assert!(cache_ram_mib(8192, "", 9_000_000_000) > cache_ram_mib(8192, "", 2_000_000_000));
    assert!(cache_ram_mib(8192, "", 9_000_000_000) > 1015);
}

/// The memory check counts the cache and the slot's checkpoints on both paths.
#[test]
fn the_memory_check_counts_the_cache_and_the_slots_checkpoints() {
    use crate::assistant::model::GPU_DEFAULT_MODEL_SHA256 as QWEN;
    let size = 5_680_522_464_u64;
    // Model 5,417 MiB + cache 1,015 MiB + slot 251 MiB + margin 1,024 MiB.
    let slot = 5 * 51_456 * 1024_u64;
    let exact = size + (1015_u64 << 20) + slot + MEMORY_MARGIN;
    assert!(enough_memory_with(Some(exact), 8192, QWEN, size).is_ok());
    let error = enough_memory_with(Some(exact - 1), 8192, QWEN, size).unwrap_err();
    assert!(error.contains("1015 MiB of prompt cache"), "{error}");
    assert!(error.contains("251 MiB of slot checkpoints"), "{error}");
    // At ctx 0 the cache is not zero: it still holds two slot states (503 MiB, rounded up), so the
    // boundary moves by the difference and no further. A tiny host underflows nothing.
    let ctx0 = u64::from(cache_ram_mib(0, QWEN, size)) << 20;
    assert_eq!(ctx0 >> 20, 503);
    let exact0 = exact - (1015 << 20) + ctx0;
    assert!(enough_memory_with(Some(exact0), 0, QWEN, size).is_ok());
    assert!(enough_memory_with(Some(exact0 - 1), 0, QWEN, size).is_err());
    assert!(enough_memory_with(Some(10), 8192, QWEN, size).is_err());
    assert!(enough_memory_with(None, 8192, QWEN, size).is_ok());
}
