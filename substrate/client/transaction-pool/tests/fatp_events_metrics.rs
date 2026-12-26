// This file is part of Substrate.

// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: GPL-3.0-or-later WITH Classpath-exception-2.0

// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with this program. If not, see <https://www.gnu.org/licenses/>.

//! Tests of transaction event metrics collection for fork-aware transaction pool.
//!
//! A transaction rejected by the views at submission gets no status events, so nothing but the
//! rejection itself can stop the events metrics collector from tracking it. Without that, peers
//! gossiping invalid transactions would grow the collector's memory without bound.
//!
//! The pool's background tasks are run by the test itself, so that it knows when the collector
//! has handled everything that was reported to it.

pub mod fatp_common;

use fatp_common::{invalid_hash, new_best_block_event, SOURCE};
use futures::{
	executor::{block_on, LocalPool},
	future::BoxFuture,
	task::LocalSpawnExt,
};
use prometheus_endpoint::Registry;
use sc_transaction_pool::{ForkAwareTxPool, Options};
use sc_transaction_pool_api::{MaintainedTransactionPool, TransactionPool};
use sp_core::traits::SpawnEssentialNamed;
use std::sync::{Arc, Mutex};
use substrate_test_runtime_client::{
	runtime::{Block, Extrinsic},
	Sr25519Keyring::*,
};
use substrate_test_runtime_transaction_pool::{uxt, TestApi};

const TRACKED_TXS_METRIC: &str = "substrate_sub_txpool_events_tracked_txs";

/// Keeps the non-blocking background tasks for the test to run.
#[derive(Clone, Default)]
struct ManualSpawner {
	tasks: Arc<Mutex<Vec<BoxFuture<'static, ()>>>>,
}

impl SpawnEssentialNamed for ManualSpawner {
	fn spawn_essential_blocking(
		&self,
		_name: &'static str,
		_group: Option<&'static str>,
		future: BoxFuture<'static, ()>,
	) {
		std::thread::spawn(move || block_on(future));
	}

	fn spawn_essential(
		&self,
		_name: &'static str,
		_group: Option<&'static str>,
		future: BoxFuture<'static, ()>,
	) {
		self.tasks.lock().expect("lock is not poisoned").push(future);
	}
}

struct TestPool {
	pool: ForkAwareTxPool<TestApi, Block>,
	api: Arc<TestApi>,
	registry: Registry,
	background_tasks: LocalPool,
}

impl TestPool {
	fn new() -> Self {
		let api = Arc::new(TestApi::with_alice_nonce(200).enable_stale_check());
		let registry = Registry::new();
		let genesis_hash = api.genesis_hash();
		let spawner = ManualSpawner::default();
		let pool = ForkAwareTxPool::new_with_background_worker(
			Options::default(),
			true.into(),
			api.clone(),
			Some(&registry),
			spawner.clone(),
			genesis_hash,
			genesis_hash,
		);

		let background_tasks = LocalPool::new();
		for task in spawner.tasks.lock().expect("lock is not poisoned").drain(..) {
			background_tasks.spawner().spawn_local(task).expect("local pool is alive");
		}

		let header01 = api.push_block(1, vec![], true);
		block_on(pool.maintain(new_best_block_event(&pool, None, header01.hash())));

		Self { pool, api, registry, background_tasks }
	}

	/// Returns the number of tracked transactions once the collector handled all reports.
	fn tracked_txs(&mut self) -> u64 {
		self.background_tasks.run_until_stalled();
		self.registry
			.gather()
			.iter()
			.find(|family| family.get_name() == TRACKED_TXS_METRIC)
			.map(|family| family.get_metric()[0].get_gauge().get_value() as u64)
			.expect("gauge is registered")
	}
}

fn alice_txs() -> Vec<Extrinsic> {
	(200..203).map(|nonce| uxt(Alice, nonce)).collect()
}

#[test]
fn fatp_events_metrics_accepted_tx_is_tracked() {
	sp_tracing::try_init_simple();
	let mut test_pool = TestPool::new();

	block_on(test_pool.pool.submit_one(invalid_hash(), SOURCE, uxt(Alice, 200)))
		.expect("valid tx is accepted");

	assert_eq!(test_pool.tracked_txs(), 1);
}

#[test]
fn fatp_events_metrics_rejected_unwatched_txs_are_not_tracked() {
	sp_tracing::try_init_simple();
	let mut test_pool = TestPool::new();

	for xt in alice_txs() {
		test_pool.api.add_invalid(&xt);
		assert!(block_on(test_pool.pool.submit_one(invalid_hash(), SOURCE, xt)).is_err());
	}

	assert_eq!(test_pool.tracked_txs(), 0);
}

#[test]
fn fatp_events_metrics_rejected_watched_txs_are_not_tracked() {
	sp_tracing::try_init_simple();
	let mut test_pool = TestPool::new();

	for xt in alice_txs() {
		test_pool.api.add_invalid(&xt);
		assert!(block_on(test_pool.pool.submit_and_watch(invalid_hash(), SOURCE, xt)).is_err());
	}

	assert_eq!(test_pool.tracked_txs(), 0);
}
