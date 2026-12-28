# Run from the checkout with make -C formal, or from this directory.
# Keep commands aligned with .github/workflows/formal-verification.yml.
ROOT := $(dir $(lastword $(MAKEFILE_LIST)))..
PYTHON ?= python3
REPORT_DIR := reports/formal/$(shell date -u +%Y%m%dT%H%M%SZ)
ARTIFACT_DIR ?= $(REPORT_DIR)/tlc

.PHONY: coq-all coq-quick coq-force tla-check kani-check validate help
.DEFAULT_GOAL := coq-all

# The driver always compiles fresh copies and runs coqchk. Reserve a new
# evidence directory so a failed rerun cannot leave a stale success summary.
coq-all: COQ_SCOPE := --all
coq-quick: COQ_SCOPE :=
coq-all coq-quick:
	cd "$(ROOT)" && mkdir -p "$(REPORT_DIR)" && mkdir "$(REPORT_DIR)/$@" && \
		$(PYTHON) formal/ci/check_coq.py $(COQ_SCOPE) --output "$(REPORT_DIR)/$@"

coq-force: coq-all

tla-check:
	cd "$(ROOT)" && bash formal/ci/test_run_tlc_ci.sh
	cd "$(ROOT)" && ARTIFACT_DIR="$(ARTIFACT_DIR)" bash formal/ci/run_tlc_ci.sh

kani-check:
	cd "$(ROOT)" && cargo kani -p neo-primitives --lib
	cd "$(ROOT)" && cargo kani -p neo-storage --lib
	cd "$(ROOT)" && cargo kani -p neo-mpt --lib
	cd "$(ROOT)" && cargo kani -p neo-execution --lib --no-default-features
	cd "$(ROOT)" && cargo kani -p neo-probe --lib
	cd "$(ROOT)" && cargo kani -p neo-keystore --lib --features tee
	cd "$(ROOT)" && cargo test -p neo-consensus --test stateright_real_service

validate: coq-all tla-check kani-check

help:
	@echo "coq-quick    Compile and kernel-check rw_set_minimal.v"
	@echo "coq-all      Check all Coq models (default, also coq-force)"
	@echo "tla-check    Test the TLC driver and run the bounded quorum checks"
	@echo "kani-check   Verify the production harnesses and run Stateright"
	@echo "validate     Run all three groups"
	@echo "Use REPORT_DIR=<new path> for Coq and TLC evidence. See formal/TOOLCHAIN-SETUP.md."
