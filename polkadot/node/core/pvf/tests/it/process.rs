// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Polkadot.

// Polkadot is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// Polkadot is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with Polkadot.  If not, see <http://www.gnu.org/licenses/>.

//! Test unexpected behaviors of the spawned processes. We test both worker processes (directly
//! spawned by the host) and job processes (spawned by the workers to securely perform PVF jobs).

use super::TestHost;
use assert_matches::assert_matches;
use codec::Encode;
use polkadot_node_core_pvf::{
	InvalidCandidate, PossiblyInvalidError, PrepareError, ValidationError,
};
use polkadot_node_primitives::PoV;
use polkadot_parachain_primitives::primitives::{
	BlockData as GenericBlockData, HeadData as GenericHeadData, ValidationResult,
};
use polkadot_primitives::PersistedValidationData;
use procfs::process;
use rusty_fork::rusty_fork_test;
use sp_core::H256;
use std::{future::Future, os::fd::AsRawFd, sync::Arc, time::Duration};
use test_parachain_adder::{hash_state, BlockData, HeadData};

const PREPARE_PROCESS_NAME: &'static str = "polkadot-prepare-worker";
const EXECUTE_PROCESS_NAME: &'static str = "polkadot-execute-worker";

const SIGNAL_KILL: i32 = 9;
const SIGNAL_STOP: i32 = 19;

fn send_signal_by_sid_and_name(
	sid: i32,
	exe_name: &'static str,
	is_direct_child: bool,
	signal: i32,
) {
	let process = find_process_by_sid_and_name(sid, exe_name, is_direct_child)
		.expect("Should have found the expected process");
	assert_eq!(unsafe { libc::kill(process.pid(), signal) }, 0);
}
fn get_num_threads_by_sid_and_name(sid: i32, exe_name: &'static str, is_direct_child: bool) -> i64 {
	let process = find_process_by_sid_and_name(sid, exe_name, is_direct_child)
		.expect("Should have found the expected process");
	process.stat().unwrap().num_threads
}

fn find_process_by_sid_and_name(
	sid: i32,
	exe_name: &'static str,
	is_direct_child: bool,
) -> Option<process::Process> {
	let all_processes: Vec<process::Process> = process::all_processes()
		.expect("Can't read /proc")
		.filter_map(|p| match p {
			Ok(p) => Some(p), // happy path
			Err(e) => match e {
				// process vanished during iteration, ignore it
				procfs::ProcError::NotFound(_) => None,
				x => {
					panic!("some unknown error: {}", x);
				},
			},
		})
		.collect();

	let mut found = None;
	for process in all_processes {
		let Ok(stat) = process.stat() else {
			continue;
		};

		if stat.session != sid || !process.exe().unwrap().to_str().unwrap().contains(exe_name) {
			continue;
		}
		// The workers are direct children of the current process, the worker job processes are not
		// (they are children of the workers).
		let process_is_direct_child = stat.ppid as u32 == std::process::id();
		if is_direct_child != process_is_direct_child {
			continue;
		}

		if found.is_some() {
			panic!("Found more than one process")
		}
		found = Some(process);
	}
	found
}

/// Sets up the test.
///
/// We run the runtime manually because `#[tokio::test]` doesn't work in `rusty_fork_test!`.
fn test_wrapper<F, Fut>(f: F)
where
	F: FnOnce(Arc<TestHost>, i32) -> Fut,
	Fut: Future<Output = ()>,
{
	let rt = tokio::runtime::Runtime::new().unwrap();
	rt.block_on(async {
		let host = Arc::new(TestHost::new().await);

		// Create a new session and get the session ID.
		let sid = unsafe { libc::setsid() };
		assert!(sid > 0);

		// Pass a clone of the host so that it does not get dropped after.
		f(host.clone(), sid).await;
	});
}

// Run these tests in their own processes with rusty-fork. They work by each creating a new session,
// then finding the child process that matches the session ID and expected process name and doing
// something with that child.
/// Returns a PVF that logs `message` at info level with the target `pvf_logging_test` and then
/// returns `result`.
fn logging_pvf(message: &str, result: &ValidationResult) -> Vec<u8> {
	const TARGET: &str = "pvf_logging_test";
	const MESSAGE_PTR: usize = 64;
	const RESULT_PTR: usize = 512;

	let fat_ptr = |ptr: usize, len: usize| ((len as u64) << 32) | ptr as u64;
	let result: String = result.encode().iter().map(|b| format!("\\{b:02x}")).collect();
	let result_len = result.len() / 3;

	let wat = format!(
		r#"(module
			(import "env" "ext_logging_log_version_1" (func $log (param i32 i64 i64)))
			(memory (export "memory") 1)
			(global (export "__heap_base") i32 (i32.const 1024))
			(data (i32.const 0) "{TARGET}")
			(data (i32.const {MESSAGE_PTR}) "{message}")
			(data (i32.const {RESULT_PTR}) "{result}")
			(func (export "validate_block") (param i32 i32) (result i64)
				(call $log (i32.const 2) (i64.const {target}) (i64.const {message_fat_ptr}))
				(i64.const {result_fat_ptr})
			)
		)"#,
		target = fat_ptr(0, TARGET.len()),
		message_fat_ptr = fat_ptr(MESSAGE_PTR, message.len()),
		result_fat_ptr = fat_ptr(RESULT_PTR, result_len),
	);
	wat::parse_str(wat).expect("wat parsing failed")
}

rusty_fork_test! {
	// The execute worker forwards the logs of the PVF to its stderr only when PVF logging is enabled.
	#[test]
	fn execute_worker_forwards_pvf_logs() {
		// Build the workers first, so that only their output ends up in the captured stderr.
		polkadot_node_core_pvf::testing::build_workers_and_get_paths();
		// The workers inherit stderr from this process.
		let stderr = tempfile::NamedTempFile::new().unwrap();
		let original_stderr = unsafe { libc::dup(libc::STDERR_FILENO) };
		assert!(original_stderr >= 0);
		assert!(unsafe { libc::dup2(stderr.as_file().as_raw_fd(), libc::STDERR_FILENO) } >= 0);
		// The workers get these directives as `RUST_LOG`.
		sc_tracing::logging::add_directives("pvf_logging_test=info");

		let result = ValidationResult {
			head_data: GenericHeadData(vec![1, 2, 3]),
			new_validation_code: None,
			upward_messages: Default::default(),
			horizontal_messages: Default::default(),
			processed_downward_messages: 0,
			hrmp_watermark: 0,
		};
		let pvd = PersistedValidationData {
			parent_head: GenericHeadData(vec![]),
			relay_parent_number: 1u32,
			relay_parent_storage_root: H256::default(),
			max_pov_size: 4096 * 1024,
		};
		let pov = PoV { block_data: GenericBlockData(vec![]) };

		let rt = tokio::runtime::Runtime::new().unwrap();
		let rets = rt.block_on(async {
			let mut rets = Vec::new();
			for (enable_pvf_logging, message) in
				[(false, "pvf logging disabled"), (true, "pvf logging enabled")]
			{
				let host =
					TestHost::new_with_config(|cfg| cfg.enable_pvf_logging = enable_pvf_logging)
						.await;
				rets.push(
					host.validate_candidate(
						&logging_pvf(message, &result),
						pvd.clone(),
						pov.clone(),
						Default::default(),
						H256::default(),
					)
					.await,
				);
			}
			rets
		});

		// Restore stderr, so that the assertion failures are visible.
		assert!(unsafe { libc::dup2(original_stderr, libc::STDERR_FILENO) } >= 0);
		let logs = std::fs::read_to_string(stderr.path()).unwrap();
		for ret in rets {
			assert_eq!(ret.expect(&logs), result);
		}
		assert!(!logs.contains("pvf logging disabled"), "{logs}");
		assert!(logs.contains("pvf logging enabled"), "{logs}");
	}

	// Everything succeeds.
	#[test]
	fn successful_prepare_and_validate() {
		test_wrapper(|host, _sid| async move {
			let parent_head = HeadData { number: 0, parent_hash: [0; 32], post_state: hash_state(0) };
			let block_data = BlockData { state: 0, add: 512 };
			let pvd = PersistedValidationData {
				parent_head: GenericHeadData(parent_head.encode()),
				relay_parent_number: 1u32,
				relay_parent_storage_root: H256::default(),
				max_pov_size: 4096 * 1024,
			};
			let pov = PoV { block_data: GenericBlockData(block_data.encode()) };
			host
				.validate_candidate(
					test_parachain_adder::wasm_binary_unwrap(),
					pvd,
					pov,
					Default::default(),
					H256::default(),
				)
				.await
				.unwrap();
		})
	}

	// What happens when the prepare worker (not the job) times out?
	#[test]
	fn prepare_worker_timeout() {
		test_wrapper(|host, sid| async move {
			let (result, _) = futures::join!(
				// Choose a job that would normally take the entire timeout.
				host.precheck_pvf(rococo_runtime::WASM_BINARY.unwrap(), Default::default()),
				// Send a stop signal to pause the worker.
				async {
					tokio::time::sleep(Duration::from_secs(1)).await;
					send_signal_by_sid_and_name(sid, PREPARE_PROCESS_NAME, true, SIGNAL_STOP);
				}
			);

			assert_matches!(result, Err(PrepareError::TimedOut));
		})
	}

	// What happens when the execute worker (not the job) times out?
	#[test]
	fn execute_worker_timeout() {
		test_wrapper(|host, sid| async move {
			// Prepare the artifact ahead of time.
			let binary = test_parachain_halt::wasm_binary_unwrap();
			host.precheck_pvf(binary, Default::default()).await.unwrap();
			let pvd = PersistedValidationData {
				parent_head: GenericHeadData(HeadData::default().encode()),
				relay_parent_number: 1u32,
				relay_parent_storage_root: H256::default(),
				max_pov_size: 4096 * 1024,
			};
			let pov = PoV { block_data: GenericBlockData(Vec::new()) };

			let (result, _) = futures::join!(
				// Choose an job that would normally take the entire timeout.
				host.validate_candidate(
					binary,
					pvd,
					pov,
					Default::default(),
					H256::default(),
				),
				// Send a stop signal to pause the worker.
				async {
					tokio::time::sleep(Duration::from_secs(1)).await;
					send_signal_by_sid_and_name(sid, EXECUTE_PROCESS_NAME, true, SIGNAL_STOP);
				}
			);

			assert_matches!(
				result,
				Err(ValidationError::Invalid(InvalidCandidate::HardTimeout))
			);
		})
	}

	// What happens when the prepare worker dies in the middle of a job?
	#[test]
	fn prepare_worker_killed_during_job() {
		test_wrapper(|host, sid| async move {
			let (result, _) = futures::join!(
				// Choose a job that would normally take the entire timeout.
				host.precheck_pvf(rococo_runtime::WASM_BINARY.unwrap(), Default::default()),
				// Run a future that kills the job while it's running.
				async {
					tokio::time::sleep(Duration::from_secs(1)).await;
					send_signal_by_sid_and_name(sid, PREPARE_PROCESS_NAME, true, SIGNAL_KILL);
				}
			);

			assert_matches!(result, Err(PrepareError::IoErr(_)));
		})
	}

	// What happens when the execute worker dies in the middle of a job?
	#[test]
	fn execute_worker_killed_during_job() {
		test_wrapper(|host, sid| async move {
			// Prepare the artifact ahead of time.
			let binary = test_parachain_halt::wasm_binary_unwrap();
			host.precheck_pvf(binary, Default::default()).await.unwrap();
			let pvd = PersistedValidationData {
				parent_head: GenericHeadData(HeadData::default().encode()),
				relay_parent_number: 1u32,
				relay_parent_storage_root: H256::default(),
				max_pov_size: 4096 * 1024,
			};
			let pov = PoV { block_data: GenericBlockData(Vec::new()) };

			let (result, _) = futures::join!(
				// Choose an job that would normally take the entire timeout.
				host.validate_candidate(
					binary,
					pvd,
					pov,
					Default::default(),
					H256::default(),
				),
				// Run a future that kills the job while it's running.
				async {
					tokio::time::sleep(Duration::from_secs(1)).await;
					send_signal_by_sid_and_name(sid, EXECUTE_PROCESS_NAME, true, SIGNAL_KILL);
				}
			);

			assert_matches!(
				result,
				Err(ValidationError::PossiblyInvalid(PossiblyInvalidError::AmbiguousWorkerDeath))
			);
		})
	}

	// What happens when the forked prepare job dies in the middle of its job?
	#[test]
	fn forked_prepare_job_killed_during_job() {
		test_wrapper(|host, sid| async move {
			let (result, _) = futures::join!(
				// Choose a job that would normally take the entire timeout.
				host.precheck_pvf(rococo_runtime::WASM_BINARY.unwrap(), Default::default()),
				// Run a future that kills the job while it's running.
				async {
					tokio::time::sleep(Duration::from_secs(1)).await;
					send_signal_by_sid_and_name(sid, PREPARE_PROCESS_NAME, false, SIGNAL_KILL);
				}
			);

			// Note that we get a more specific error if the job died than if the whole worker died.
			assert_matches!(
				result,
				Err(PrepareError::JobDied{ err, job_pid: _ }) if err == "received signal: SIGKILL"
			);
		})
	}

	// What happens when the forked execute job dies in the middle of its job?
	#[test]
	fn forked_execute_job_killed_during_job() {
		test_wrapper(|host, sid| async move {
			// Prepare the artifact ahead of time.
			let binary = test_parachain_halt::wasm_binary_unwrap();
			host.precheck_pvf(binary, Default::default()).await.unwrap();
			let pvd = PersistedValidationData {
				parent_head: GenericHeadData(HeadData::default().encode()),
				relay_parent_number: 1u32,
				relay_parent_storage_root: H256::default(),
				max_pov_size: 4096 * 1024,
			};
			let pov = PoV { block_data: GenericBlockData(Vec::new()) };

			let (result, _) = futures::join!(
				// Choose a job that would normally take the entire timeout.
				host.validate_candidate(
					binary,
					pvd,
					pov,
					Default::default(),
					H256::default(),
				),
				// Run a future that kills the job while it's running.
				async {
					tokio::time::sleep(Duration::from_secs(1)).await;
					send_signal_by_sid_and_name(sid, EXECUTE_PROCESS_NAME, false, SIGNAL_KILL);
				}
			);

			// Note that we get a more specific error if the job died than if the whole worker died.
			assert_matches!(
				result,
				Err(ValidationError::PossiblyInvalid(PossiblyInvalidError::AmbiguousJobDeath(err)))
					if err == "received signal: SIGKILL"
			);
		})
	}

	// Ensure that the spawned prepare worker is single-threaded.
	//
	// See `run_worker` for why we need this invariant.
	#[test]
	fn ensure_prepare_processes_have_correct_num_threads() {
		test_wrapper(|host, sid| async move {
			let _ = futures::join!(
				// Choose a job that would normally take the entire timeout.
				host.precheck_pvf(rococo_runtime::WASM_BINARY.unwrap(), Default::default()),
				// Run a future that kills the job while it's running.
				async {
					tokio::time::sleep(Duration::from_secs(1)).await;
					assert_eq!(
						get_num_threads_by_sid_and_name(sid, PREPARE_PROCESS_NAME, true),
						1
					);
					// Child job should have three threads: main thread, execute thread, CPU time
					// monitor, and memory tracking.
					assert_eq!(
						get_num_threads_by_sid_and_name(sid, PREPARE_PROCESS_NAME, false),
						polkadot_node_core_pvf_prepare_worker::PREPARE_WORKER_THREAD_NUMBER as i64,
					);

					// End the test.
					send_signal_by_sid_and_name(sid, PREPARE_PROCESS_NAME, true, SIGNAL_KILL);
				}
			);
		})
	}

	// Ensure that the spawned execute worker is single-threaded.
	//
	// See `run_worker` for why we need this invariant.
	#[test]
	fn ensure_execute_processes_have_correct_num_threads() {
		test_wrapper(|host, sid| async move {
			// Prepare the artifact ahead of time.
			let binary = test_parachain_halt::wasm_binary_unwrap();
			host.precheck_pvf(binary, Default::default()).await.unwrap();
			let pvd = PersistedValidationData {
				parent_head: GenericHeadData(HeadData::default().encode()),
				relay_parent_number: 1u32,
				relay_parent_storage_root: H256::default(),
				max_pov_size: 4096 * 1024,
			};
			let pov = PoV { block_data: GenericBlockData(Vec::new()) };

			let _ = futures::join!(
				// Choose a job that would normally take the entire timeout.
				host.validate_candidate(
					binary,
					pvd,
					pov,
					Default::default(),
					H256::default(),
				),
				// Run a future that tests the thread count while the worker is running.
				async {
					tokio::time::sleep(Duration::from_secs(1)).await;
					assert_eq!(
						get_num_threads_by_sid_and_name(sid, EXECUTE_PROCESS_NAME, true),
						1
					);
					// Child job should have three threads: main thread, execute thread, and CPU
					// time monitor.
					assert_eq!(
						get_num_threads_by_sid_and_name(sid, EXECUTE_PROCESS_NAME, false),
						polkadot_node_core_pvf_execute_worker::EXECUTE_WORKER_THREAD_NUMBER as i64,
					);

					// End the test.
					send_signal_by_sid_and_name(sid, EXECUTE_PROCESS_NAME, true, SIGNAL_KILL);
				}
			);
		})
	}
}
