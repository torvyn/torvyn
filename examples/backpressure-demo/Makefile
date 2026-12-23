.PHONY: build run trace bench check clean

# Build both components to WebAssembly, into .torvyn/build.
build:
	torvyn build

# Run the pipeline.
run: build
	torvyn run

# Run with tracing; --show-backpressure adds each stream's backpressure.
trace: build
	torvyn trace --show-backpressure --limit 3

# Report throughput, latency, backpressure events and each queue's peak.
bench: build
	torvyn bench --warmup 0s

# Validate contracts and topology without running.
check:
	torvyn check
	torvyn link

clean:
	rm -rf .torvyn
	cd components/fast-source && cargo clean
	cd components/slow-sink && cargo clean
