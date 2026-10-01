#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

clean=false
run_tests=false
profile=release
for argument in "$@"; do
	case "$argument" in
		--clean) clean=true ;;
		--debug) profile=debug ;;
		--test) run_tests=true ;;
		--help|-h)
			printf 'Usage: %s [--clean] [--debug] [--test]\n' "$0"
			printf 'Build Mimir, optionally cleaning its artifacts or running tests first.\n'
			exit 0
			;;
		*) printf 'Unknown option: %s\n' "$argument" >&2; exit 2 ;;
	esac
done

command -v cargo >/dev/null || { printf 'Cargo is required. Install stable Rust 1.88 or newer.\n' >&2; exit 1; }

calculate_jobs() {
	local cores memory_mb jobs memory_jobs
	cores=$(getconf _NPROCESSORS_ONLN 2>/dev/null || printf '1')
	jobs=$((cores > 1 ? cores - 1 : 1))
	if [[ -r /proc/meminfo ]]; then
		memory_mb=$(awk '/^MemAvailable:/ { print int($2 / 1024); exit }' /proc/meminfo)
		if [[ -n "$memory_mb" ]]; then
			memory_jobs=$(((memory_mb - 2048) / 1500))
			((memory_jobs < 1)) && memory_jobs=1
			((jobs > memory_jobs)) && jobs=$memory_jobs
		fi
	fi
	((jobs > 16)) && jobs=16
	printf '%s\n' "$jobs"
}

if [[ -z "${CARGO_BUILD_JOBS:-}" ]]; then
	export CARGO_BUILD_JOBS
	CARGO_BUILD_JOBS=$(calculate_jobs)
fi
printf 'Using %s parallel build jobs\n' "$CARGO_BUILD_JOBS"

if $clean; then cargo clean --package mimir; fi
if $run_tests; then cargo test --locked --package mimir; fi
build_options=()
if [[ "$profile" == release ]]; then build_options+=(--release); fi
cargo build --locked --package mimir "${build_options[@]}"

target_dir="${CARGO_TARGET_DIR:-$repo_root/target}"
printf 'Built %s/%s/mimir\n' "$target_dir" "$profile"
