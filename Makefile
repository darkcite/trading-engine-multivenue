.PHONY: help build build-release test test-fast nextest fmt lint \
	check alloc-assert copy-audit fuzz-quick bench bench-check coverage \
	run-paper clean py-test py-lint \
	license-check sync-license license-deps

help:
	@echo "targets:"
	@echo "  build           cargo build --workspace"
	@echo "  build-release   cargo build --release --workspace"
	@echo "  test            cargo nextest run --workspace"
	@echo "  test-fast       cargo test --workspace --lib (skip integration/bench compile)"
	@echo "  nextest         alias for test"
	@echo "  fmt             cargo fmt --all"
	@echo "  lint            cargo clippy --workspace --all-targets -- -D warnings"
	@echo "  check           cargo check --workspace --all-targets"
	@echo "  alloc-assert    cargo test --test alloc_assertions --release"
	@echo "  copy-audit      zero-copy ratchet: scripts/copy-audit.sh vs its baseline (offline, fast)"
	@echo "  fuzz-quick      cargo fuzz run polymarket_clob_frame -- -max_total_time=60"
	@echo "  bench           cargo bench --workspace"
	@echo "  bench-check     gate the hot_path bench against crates/bench/baselines/hot_path.json"
	@echo "  coverage        cargo llvm-cov --workspace --html (line + branch coverage)"
	@echo "  run-paper       cargo run --release -p cli -- run --paper --env-file ./.env"
	@echo "  py-test         cd claude-worker && uv run pytest"
	@echo "  py-lint         cd claude-worker && uv run ruff check"
	@echo "  license-check   SPDX header + LICENSE/NOTICE sync gate (offline, fast)"
	@echo "  sync-license    refresh claude-worker/{LICENSE,NOTICE} from the root copies"
	@echo "  license-deps    cargo deny check licenses + regenerate THIRD-PARTY-NOTICES.md"
	@echo "  clean           cargo clean"

build:
	cargo build --workspace

build-release:
	cargo build --release --workspace

test: nextest

nextest:
	cargo nextest run --workspace

test-fast:
	cargo test --workspace --lib --bins

fmt:
	cargo fmt --all

lint:
	cargo clippy --workspace --all-targets -- -D warnings

# The build profiles (crates/cli/Cargo.toml [features]): the default gates
# never compile them.
.PHONY: lint-profiles
lint-profiles:
	cargo clippy -p cli --all-targets --no-default-features --features profile-bin15 -- -D warnings
	cargo clippy -p cli --all-targets --no-default-features --features profile-recorder -- -D warnings

check:
	cargo check --workspace --all-targets

alloc-assert:
	# --test-threads=1 is REQUIRED: the CountingAllocator uses process-
	# global atomic counters, so parallel test threads pollute each
	# other's AllocGuard delta. Since HK14 (A-S7-101) one thread-local
	# flag keeps the main thread -- libtest's runner -- out of the count;
	# the counters themselves stay global, so serial execution is still
	# what isolates one test from another.
	cargo test -p bench --test alloc_assertions --release -- --nocapture --test-threads=1

copy-audit:
	# Offline, ~1 s. The zero-COPY gate beside the zero-ALLOCATION one
	# (operator ruling 2026-09-19): every byte-copy verb in the exec lane,
	# core-net, core-ring, all nine ingress crates (binance since BX0, the
	# other eight since the 2026-09-24 ZC pass), ingress-hypercall (born
	# inside the gate, HC3) and the HYPARB crates
	# either carries a `// COPY:` justification within
	# the eight lines above it, or is in
	# scripts/copy-audit-baseline.txt
	# (pre-E1 legacy debt, may only shrink). A NEW unmarked copy fails.
	# Judged by the `zero-copy-auditor` agent; this is the mechanical half.
	# The self-test first proves the sweep's reading of #[cfg(test)] items.
	bash scripts/copy-audit-selftest.sh
	bash scripts/copy-audit.sh

fuzz-quick:
	cargo fuzz run polymarket_clob_frame -- -max_total_time=60

bench:
	cargo bench --workspace

bench-check:
	# Run the hot_path bench and gate it against the checked-in baseline
	# (crates/bench/baselines/hot_path.json, medians on the Apple M4 Pro).
	# Fails if a sample regresses beyond `tolerance_pct`, or has no result
	# from THIS run: --since rejects results written before it started.
	since=$$(date +%s) && \
	cargo bench -p bench --bench hot_path -- \
		--warm-up-time 1 --measurement-time 2 --sample-size 50 && \
	python3 crates/bench/baselines/check_regression.py --since "$$since"

coverage:
	# Requires `cargo install cargo-llvm-cov` (one-time). Writes HTML
	# report to target/llvm-cov/html. Excludes the bench crate so the
	# alloc-assertion harness doesn't pollute the report.
	cargo llvm-cov --workspace --html --exclude bench -- --test-threads=1

run-paper:
	cargo run --release -p cli -- run --paper --env-file ./.env

py-test:
	cd claude-worker && uv run pytest

py-lint:
	cd claude-worker && uv run ruff check

# ---- licensing (docs/arch/license-audit-2026-08-27.md — archived, still the authority) ----

license-check:
	# Offline, no toolchain, ~1 s. Every tracked .rs/.py/.sh must carry the
	# SPDX identifier in its first 3 lines, and the claude-worker copies of
	# LICENSE/NOTICE must be byte-identical to the root originals — without
	# them the built wheel ships with no license file at all (Apache-2.0
	# §4(a)/§4(d)). Two further guards keep git-excluded material excluded:
	# a TRACKED research one-shot fails (the only way one comes back is
	# `git add -f`, which must fail loudly rather than land quietly), and so
	# does NAMING excluded material anywhere but its owning authority doc —
	# a reference outliving the file is how a permanent doc comes to point
	# at nothing. Owners: research one-shots ->
	# docs/arch/research-tools-exclusion-plan.md; external corpus ->
	# docs/arch/license-audit-2026-08-27.md G8. Both live in docs/arch
	# (archived 2026-09-02, operator order) which is exempt wholesale as
	# closed history; this Makefile is exempt because it holds the patterns.
	# PVM (00-INDEX v4 §3.16.6, one allow-list; impl-06 v4 §4.10): a tracked .pine is ours only
	# under tests/conformance/** (TradingView-oracle fixtures) or
	# crates/*/tests/** (hand-written test scripts), and carries the SPDX pair
	# like any source; harvested Pine is a runtime artifact and fails anywhere
	# else. Corpus containers, impl-09 v4 §3.6 C1-C4 (C1 a corpus/ component,
	# C2 *.html.zst, C3 endpoints.json lib.lock, C4 index libs dedup builtins
	# buckets topn-strategies topn-indicators libs-want fetchlog .jsonl) and
	# C5 manual.tsv (the harvest's provenance ledger, AMEND-harvest 2026-10-29)
	# fail everywhere. Once PVM-6a has landed (tests/conformance/manifest.tsv
	# is tracked) at least 300 fixture scripts must stay tracked, so the gate
	# can never be satisfied by untracking our own fixtures.
	@fail=0; n=0; \
	for f in $$(git ls-files '*.rs' '*.py' '*.sh' '*.pine'); do \
		n=$$((n+1)); \
		head -3 "$$f" | grep -q 'SPDX-License-Identifier: Apache-2.0' || \
			{ echo "  missing SPDX header: $$f"; fail=1; }; \
	done; \
	cmp -s LICENSE claude-worker/LICENSE || \
		{ echo "  drift: claude-worker/LICENSE != LICENSE  (run: make sync-license)"; fail=1; }; \
	cmp -s NOTICE claude-worker/NOTICE || \
		{ echo "  drift: claude-worker/NOTICE != NOTICE  (run: make sync-license)"; fail=1; }; \
	grep -q '^license' fuzz/Cargo.toml || \
		{ echo "  fuzz/Cargo.toml has no license key (workspace-excluded — it cannot inherit)"; fail=1; }; \
	if [ -f claude-worker/kronos.lock ]; then \
		grep -q '^license *= *"MIT"' claude-worker/kronos.lock || \
			{ echo "  claude-worker/kronos.lock: [upstream] names no MIT license"; fail=1; }; \
		grep -q 'kronos.lock' NOTICE || \
			{ echo "  NOTICE carries no attribution for the kronos.lock artifacts"; \
			  echo "    (the snapshot + weights are fetched and EXECUTED but never"; \
			  echo "     vendored; cargo-about cannot see them — NOTICE is their home)"; fail=1; }; \
	fi; \
	if git ls-files 'docs/research/**' | grep -q .; then \
		echo "  tracked file(s) under docs/research/ — research material NEVER enters git"; \
		echo "    (operator law 2026-09-02; the tree is gitignored — a forced add is the"; \
		echo "     only way one lands, and it must fail loudly here)"; \
		git ls-files 'docs/research/**' | sed 's/^/    /'; \
		fail=1; \
	fi; \
	bad_pine=$$(git ls-files '*.pine' | grep -Ev '^(tests/conformance/|crates/[^/]+/tests/)'); \
	if [ -n "$$bad_pine" ]; then \
		echo "  tracked .pine outside tests/conformance/ and crates/*/tests/ (00-INDEX v4 §3.16.6):"; \
		echo "$$bad_pine" | sed 's/^/    /'; \
		echo "    (harvested Pine is a runtime artifact under ~/multivenue/, never tracked)"; \
		fail=1; \
	fi; \
	bad_corpus=$$(git ls-files ':(glob)**/corpus/**' ':(glob)**/*.html.zst' \
		':(glob)**/endpoints.json' ':(glob)**/lib.lock' \
		':(glob)**/index.jsonl' ':(glob)**/libs.jsonl' ':(glob)**/dedup.jsonl' \
		':(glob)**/builtins.jsonl' ':(glob)**/buckets.jsonl' \
		':(glob)**/topn-strategies.jsonl' ':(glob)**/topn-indicators.jsonl' \
		':(glob)**/libs-want.jsonl' ':(glob)**/fetchlog.jsonl' \
		':(glob)**/manual.tsv'); \
	if [ -n "$$bad_corpus" ]; then \
		echo "  tracked corpus container(s), impl-09 §3.6 C1-C5 — they fail everywhere (00-INDEX v4 §3.16.6):"; \
		echo "$$bad_corpus" | sed 's/^/    /'; \
		fail=1; \
	fi; \
	if git ls-files --error-unmatch tests/conformance/manifest.tsv >/dev/null 2>&1; then \
		n_fix=$$(git ls-files ':(glob)tests/conformance/fixtures/**/*.pine' | wc -l | tr -d ' '); \
		if [ "$$n_fix" -lt 300 ]; then \
			echo "  only $$n_fix tracked conformance fixtures under tests/conformance/fixtures/ (PVM-6a requires >= 300)"; \
			echo "    (the .pine gate must never pass by untracking our own fixtures)"; \
			fail=1; \
		fi; \
	fi; \
	if git ls-files --error-unmatch 'claude-worker/tools_*.py' >/dev/null 2>&1; then \
		echo "  tracked research one-shot(s) — must stay git-excluded:"; \
		git ls-files 'claude-worker/tools_*.py' | sed 's/^/    /'; \
		echo "    (docs/arch/research-tools-exclusion-plan.md; promote into src/claude_worker/ instead)"; \
		fail=1; \
	fi; \
	refs=$$(git grep -nE 'tools_[a-z0-9_]*\.py|EXTERNAL STRATEGIES TO ONBOARD' -- \
		':!:Makefile' ':!:.gitignore' ':!:docs/arch'); \
	if [ -n "$$refs" ]; then \
		echo "  git-excluded material named outside its owning authority doc:"; \
		echo "$$refs" | sed 's/^/    /'; \
		echo "    owners: research one-shots -> docs/arch/research-tools-exclusion-plan.md;"; \
		echo "            external corpus     -> docs/arch/license-audit-2026-08-27.md (G8)"; \
		echo "    Point at the owner doc instead of naming the file or tree."; \
		fail=1; \
	fi; \
	if [ $$fail -ne 0 ]; then echo "license-check: FAILED"; exit 1; fi; \
	echo "license-check: OK ($$n source files, LICENSE/NOTICE in sync)"

sync-license:
	# claude-worker is its own PEP 621 project root; PEP 639 license-files
	# cannot reference paths outside it, so the root files are copied in.
	cp LICENSE NOTICE claude-worker/
	@echo "sync-license: OK"

license-deps:
	# Requires: cargo install cargo-deny cargo-about (see CLAUDE.md on the
	# 1.88.0 toolchain pin — install +stable from $$HOME if the in-repo
	# install trips it). Run this whenever a dependency is added, changed
	# or removed, and commit the regenerated notices with that change.
	cargo deny check licenses
	# Write via a temp file: a plain `> THIRD-PARTY-NOTICES.md` truncates the
	# committed notices to zero bytes the instant the generate step fails,
	# which is exactly how a binary ships with an empty attribution file.
	cargo about generate about.hbs > THIRD-PARTY-NOTICES.md.tmp
	mv THIRD-PARTY-NOTICES.md.tmp THIRD-PARTY-NOTICES.md
	@echo "license-deps: OK — THIRD-PARTY-NOTICES.md regenerated."
	@echo "  Ship LICENSE + NOTICE + THIRD-PARTY-NOTICES.md beside ANY distributed binary."

clean:
	cargo clean

# TERM (plan §4.11.1): the terminal UI's own gates — host tests, wasm32
# clippy, the bundle build, and the glue hash (scripts/terminal-ui-glue-check.sh).
.PHONY: terminal-ui-gates
terminal-ui-gates:
	cd terminal-ui && cargo test --workspace
	cd terminal-ui && cargo clippy --workspace --all-targets -- -D warnings
	cd terminal-ui && cargo clippy --workspace --lib --target wasm32-unknown-unknown -- -D warnings
	terminal-ui/scripts/terminal-ui-build.sh
	terminal-ui/scripts/terminal-ui-glue-check.sh
