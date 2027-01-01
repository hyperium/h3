# v0.1.3 (2026-12-10)
* **Breaking change.** `accept_bi()` now returns a `BiStreamResolver` for each accepted stream. Call `resolve().await` to get the `AcceptedBi` value. Resolving separately lets the accept loop keep accepting streams while another task waits for a stream's first frame.
* Update to `h3` v0.0.9 and `h3-datagram` v0.0.3

# v0.1.2 (2025-05-06)
* use new h3 error types
* some code cleanup

# v0.1.1
* update dependencies 
* move datagram logic to its own crate
