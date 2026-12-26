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

//! JSON-RPC specific middleware.

use std::{
	future::Future,
	num::NonZeroU32,
	time::{Duration, Instant},
};

use governor::{clock::Clock, Jitter};
use jsonrpsee::{
	core::server::BatchResponseBuilder,
	server::middleware::rpc::{Batch, BatchEntry, Notification, RpcServiceT},
	types::{ErrorObject, Id, Request},
	MethodResponse,
};

mod metrics;
mod node_health;
mod rate_limit;

pub use metrics::*;
pub use node_health::*;
pub use rate_limit::*;

const MAX_JITTER: Duration = Duration::from_millis(50);
const MAX_RETRIES: usize = 10;

/// JSON-RPC middleware layer.
#[derive(Debug, Clone)]
pub struct MiddlewareLayer {
	rate_limit: Option<RateLimit>,
	metrics: Option<Metrics>,
	max_batch_response_size: usize,
}

impl MiddlewareLayer {
	/// Create an empty MiddlewareLayer.
	///
	/// The middleware builds batch responses itself, so `max_batch_response_size` should be the
	/// maximum response size of the server in bytes.
	pub fn new(max_batch_response_size: usize) -> Self {
		Self { rate_limit: None, metrics: None, max_batch_response_size }
	}

	/// Enable new rate limit middleware enforced per minute.
	pub fn with_rate_limit_per_minute(self, n: NonZeroU32) -> Self {
		Self { rate_limit: Some(RateLimit::per_minute(n)), ..self }
	}

	/// Enable metrics middleware.
	pub fn with_metrics(self, metrics: Metrics) -> Self {
		Self { metrics: Some(metrics), ..self }
	}

	/// Register a new websocket connection.
	pub fn ws_connect(&self) {
		self.metrics.as_ref().map(|m| m.ws_connect());
	}

	/// Register that a websocket connection was closed.
	pub fn ws_disconnect(&self, now: Instant) {
		self.metrics.as_ref().map(|m| m.ws_disconnect(now));
	}
}

impl<S> tower::Layer<S> for MiddlewareLayer {
	type Service = Middleware<S>;

	fn layer(&self, service: S) -> Self::Service {
		Middleware {
			service,
			rate_limit: self.rate_limit.clone(),
			metrics: self.metrics.clone(),
			max_batch_response_size: self.max_batch_response_size,
		}
	}
}

/// JSON-RPC middleware that handles metrics
/// and rate-limiting.
///
/// These are part of the same middleware
/// because the metrics needs to know whether
/// a call was rate-limited or not because
/// it will impact the roundtrip for a call.
#[derive(Clone)]
pub struct Middleware<S> {
	service: S,
	rate_limit: Option<RateLimit>,
	metrics: Option<Metrics>,
	max_batch_response_size: usize,
}

impl<S> RpcServiceT for Middleware<S>
where
	S: RpcServiceT<
			MethodResponse = MethodResponse,
			BatchResponse = MethodResponse,
			NotificationResponse = MethodResponse,
		> + Send
		+ Sync
		+ Clone
		+ 'static,
{
	type MethodResponse = MethodResponse;
	type BatchResponse = MethodResponse;
	type NotificationResponse = MethodResponse;

	fn call<'a>(&self, req: Request<'a>) -> impl Future<Output = Self::MethodResponse> + Send + 'a {
		let now = Instant::now();

		self.metrics.as_ref().map(|m| m.on_call(&req));

		let service = self.service.clone();
		let rate_limit = self.rate_limit.clone();
		let metrics = self.metrics.clone();

		async move {
			let mut is_rate_limited = false;

			if let Some(limit) = rate_limit.as_ref() {
				let mut attempts = 0;
				let jitter = Jitter::up_to(MAX_JITTER);

				loop {
					if attempts >= MAX_RETRIES {
						metrics.as_ref().map(|m| m.on_rejected(&req));
						return reject_too_many_calls(req.id);
					}

					if let Err(rejected) = limit.inner.check() {
						metrics.as_ref().map(|m| m.on_retry(&req));
						tokio::time::sleep(jitter + rejected.wait_time_from(limit.clock.now()))
							.await;
					} else {
						break;
					}

					is_rate_limited = true;
					attempts += 1;
				}
			}

			let rp = service.call(req.clone()).await;
			metrics.as_ref().map(|m| m.on_response(&req, &rp, is_rate_limited, now));

			rp
		}
	}

	// The inner service would process the calls of a batch without rate limit and metrics.
	fn batch<'a>(&self, batch: Batch<'a>) -> impl Future<Output = Self::BatchResponse> + Send + 'a {
		let mut batch_rp = BatchResponseBuilder::new_with_limit(self.max_batch_response_size);
		let this = self.clone();

		async move {
			let mut got_notification = false;

			for entry in batch.into_iter() {
				match entry {
					Ok(BatchEntry::Call(req)) => {
						let rp = this.call(req).await;
						if let Err(too_large) = batch_rp.append(rp) {
							return too_large;
						}
					},
					Ok(BatchEntry::Notification(n)) => {
						got_notification = true;
						this.notification(n).await;
					},
					Err(err) => {
						let (err, id) = err.into_parts();
						if let Err(too_large) = batch_rp.append(MethodResponse::error(id, err)) {
							return too_large;
						}
					},
				}
			}

			// A batch of only notifications is not replied to, whereas an empty batch is an
			// invalid request.
			if batch_rp.is_empty() && got_notification {
				MethodResponse::notification()
			} else {
				MethodResponse::from_batch(batch_rp.finish())
			}
		}
	}

	fn notification<'a>(
		&self,
		n: Notification<'a>,
	) -> impl Future<Output = Self::NotificationResponse> + Send + 'a {
		self.service.notification(n)
	}
}

fn reject_too_many_calls(id: Id) -> MethodResponse {
	MethodResponse::error(id, ErrorObject::owned(-32999, "RPC rate limit exceeded", None::<()>))
}

#[cfg(test)]
mod tests {
	use super::*;
	use jsonrpsee::{
		types::{Id, TwoPointZero},
		ResponsePayload,
	};
	use prometheus_endpoint::Registry;
	use std::borrow::Cow;
	use tower::Layer;

	/// Inner service that answers every call with the name of the called method.
	#[derive(Clone)]
	struct EchoMethod;

	impl RpcServiceT for EchoMethod {
		type MethodResponse = MethodResponse;
		type BatchResponse = MethodResponse;
		type NotificationResponse = MethodResponse;

		fn call<'a>(
			&self,
			req: Request<'a>,
		) -> impl Future<Output = Self::MethodResponse> + Send + 'a {
			async move {
				let method = req.method.to_string();
				MethodResponse::response(req.id, ResponsePayload::success(method), usize::MAX)
			}
		}

		fn batch<'a>(&self, _: Batch<'a>) -> impl Future<Output = Self::BatchResponse> + Send + 'a {
			async { panic!("The middleware must handle the calls of a batch itself") }
		}

		fn notification<'a>(
			&self,
			_: Notification<'a>,
		) -> impl Future<Output = Self::NotificationResponse> + Send + 'a {
			async { MethodResponse::notification() }
		}
	}

	fn batch(methods: &[&'static str]) -> Batch<'static> {
		let mut batch = Batch::new();
		for (id, method) in methods.iter().enumerate() {
			batch.push(Request {
				jsonrpc: TwoPointZero,
				id: Id::Number(id as u64),
				method: Cow::Borrowed(method),
				params: None,
				extensions: Default::default(),
			});
		}
		batch
	}

	fn counter_sum(registry: &Registry, name: &str) -> u64 {
		registry
			.gather()
			.iter()
			.filter(|family| family.get_name() == name)
			.flat_map(|family| family.get_metric())
			.map(|metric| metric.get_counter().get_value() as u64)
			.sum()
	}

	#[tokio::test]
	async fn batch_calls_go_through_the_middleware() {
		let registry = Registry::new();
		let metrics = RpcMetrics::new(Some(&registry)).unwrap().unwrap();
		let middleware = MiddlewareLayer::new(usize::MAX)
			.with_metrics(Metrics::new(metrics, "ws"))
			.layer(EchoMethod);

		let rp = middleware.batch(batch(&["foo", "bar"])).await;

		assert_eq!(
			rp.as_json().get(),
			r#"[{"jsonrpc":"2.0","id":0,"result":"foo"},{"jsonrpc":"2.0","id":1,"result":"bar"}]"#
		);
		assert_eq!(counter_sum(&registry, "substrate_rpc_calls_started"), 2);
		assert_eq!(counter_sum(&registry, "substrate_rpc_calls_finished"), 2);
	}

	#[tokio::test]
	async fn batch_response_size_is_limited() {
		let response_len = r#"{"jsonrpc":"2.0","id":0,"result":"foo"}"#.len();

		// One response fits, with the brackets of the batch.
		let middleware = MiddlewareLayer::new(response_len + 2).layer(EchoMethod);
		let rp = middleware.batch(batch(&["foo"])).await;
		assert!(rp.is_success(), "{}", rp.as_json());

		// Two responses don't.
		let rp = middleware.batch(batch(&["foo", "bar"])).await;
		assert!(rp.is_error(), "{}", rp.as_json());
	}
}
