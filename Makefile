# Neo Rust Node Makefile
# R3E Network <jimmy@r3e.network>

# Variables
CARGO = cargo
HOST_TARGET ?= $(shell rustc -vV | sed -n 's/^host: //p')
ifeq ($(OS),Windows_NT)
PYTHON ?= python
BIN_EXT = .exe
RELEASE_FEATURES ?= full,ai-first,tee,windows-tpm
else
PYTHON ?= python3
BIN_EXT =
RELEASE_FEATURES ?= full,ai-first,tee
endif
DOCKER = docker
DOCKER_IMAGE = neo-rust-node
DOCKER_TAG = latest
TARGET_DIR = $(or $(CARGO_TARGET_DIR),target)
BUILD_DIR = $(TARGET_DIR)$(if $(CARGO_BUILD_TARGET),/$(CARGO_BUILD_TARGET))
RELEASE_DIR = $(BUILD_DIR)/release
DEBUG_DIR = $(BUILD_DIR)/debug
DIST_BUILD_DIR = $(TARGET_DIR)/$(HOST_TARGET)/release
NODE_RELEASE_ARGS = --locked --release -p neo-node --features $(RELEASE_FEATURES)
DATA_DIR = data
CLI_BIN = neo-node
WEB_TARGET = wasm32-unknown-unknown
WEB_WASM = $(TARGET_DIR)/$(WEB_TARGET)/release/neo_web.wasm
WEB_OUT = $(TARGET_DIR)/web
MAINNET_CONFIG ?=
TESTNET_CONFIG ?=
CONFIG ?= config/config.example.toml
MAINNET_ARGS = $(if $(MAINNET_CONFIG),--config $(MAINNET_CONFIG),--network mainnet)
TESTNET_ARGS = $(if $(TESTNET_CONFIG),--config $(TESTNET_CONFIG),--network testnet)
BACKUP_DIR ?= backups
ADMIN_URL ?= http://127.0.0.1:$(if $(NEO_ADMIN_PORT),$(NEO_ADMIN_PORT),49340)

# Color codes for output
GREEN = \033[0;32m
YELLOW = \033[0;33m
RED = \033[0;31m
NC = \033[0m # No Color

# Default target
.PHONY: help
help:
	@echo "$(GREEN)Neo Rust Node - Available Commands:$(NC)"
	@echo ""
	@echo "$(YELLOW)Building:$(NC)"
	@echo "  make build          - Build the node in debug mode"
	@echo "  make build-release  - Build the release node ($(RELEASE_FEATURES))"
	@echo "  make build-all      - Build every workspace crate"
	@echo "  make build-web      - Build the browser light client (neo-web, WebAssembly) into target/web"
	@echo "  make clean          - Clean build artifacts"
	@echo ""
	@echo "$(YELLOW)Running:$(NC)"
	@echo "  make run            - Run the mainnet profile ($(MAINNET_ARGS))"
	@echo "  make run-testnet    - Run the testnet profile ($(TESTNET_ARGS))"
	@echo "  make run-mainnet    - Run neo-node on mainnet (explicit target)"
	@echo "  make run-release    - Run neo-node in release mode"
	@echo "  make run-daemon     - Run neo-node in background (testnet config)"
	@echo "  make serve-web      - Serve the browser light client (after build-web) at http://127.0.0.1:8765"
	@echo ""
	@echo "$(YELLOW)Docker:$(NC)"
	@echo "  make docker         - Build Docker image"
	@echo "  make docker-run     - Run the built image (TestNet, loopback health on 8080)"
	@echo "  make docker-stop    - Stop Docker container"
	@echo "  make docker-logs    - View Docker logs"
	@echo "  make docker-clean   - Remove Docker image"
	@echo ""
	@echo "$(YELLOW)Docker Compose:$(NC)"
	@echo "  make compose-up     - Start docker-compose stack (neo-node)"
	@echo "  make compose-down   - Stop docker-compose stack"
	@echo "  make compose-logs   - Tail neo-node logs from docker-compose"
	@echo "  make compose-ps     - Show docker-compose container status"
	@echo "  make compose-monitor - Start Prometheus, Alertmanager and Grafana (monitoring/docker-compose.yml)"
	@echo ""
	@echo "$(YELLOW)Development:$(NC)"
	@echo "  make test           - Run all tests"
	@echo "  make test-unit      - Run unit tests"
	@echo "  make test-integration - Run integration tests"
	@echo "  make fmt            - Format code"
	@echo "  make fmt-check      - Check workspace formatting without modifying files"
	@echo "  make clippy         - Run clippy linter"
	@echo "  make check          - Check code without building"
	@echo "  make doc            - Generate documentation"
	@echo "  make check-config   - Validate a TOML config without starting the node (CONFIG=<path>)"
	@echo "  make check-storage  - Validate storage backend connectivity for a config (CONFIG=<path>)"
	@echo "  make check-all      - Run both config and storage checks (CONFIG=<path>)"
	@echo "  make preflight      - Run check-all for bundled mainnet and testnet configs"
	@echo ""
	@echo "$(YELLOW)Database:$(NC)"
	@echo "  make db-clean       - Retired legacy layout (never removes node data)"
	@echo "  make db-backup      - Consistent backup with the node stopped (neo-node --backup-dir)"
	@echo "  make db-restore     - Put a backup back in place (node must be stopped)"
	@echo "  make backup-rocksdb - Online backup through --web (ADMIN_URL, NEO_ADMIN_TOKEN_FILE)"
	@echo ""
	@echo "$(YELLOW)Release:$(NC)"
	@echo "  make release        - Stage neo-node, neo-anvil and neo-validator in dist/bin"
	@echo "  make dist           - Write the native archive and SHA-256 to dist/ (Python 3.11+)"

# Building targets
.PHONY: build
build:
	@echo "$(GREEN)Building Neo node in debug mode...$(NC)"
	$(CARGO) build --locked -p neo-node --target-dir "$(TARGET_DIR)"
	@echo "$(GREEN)Build complete!$(NC)"

.PHONY: build-release
build-release:
	@echo "$(GREEN)Building Neo node in release mode...$(NC)"
	$(CARGO) build $(NODE_RELEASE_ARGS) --target-dir "$(TARGET_DIR)"
	@echo "$(GREEN)Release build complete!$(NC)"

.PHONY: build-all
build-all:
	@echo "$(GREEN)Building all workspace crates...$(NC)"
	$(CARGO) build --locked --workspace
	@echo "$(GREEN)Workspace build complete!$(NC)"

# Browser light client (neo-web): the WebAssembly module plus its page, gathered
# in one folder that any static HTTP server can hand out.
.PHONY: build-web
build-web:
	@echo "$(GREEN)Building the browser light client (WebAssembly)...$(NC)"
	$(CARGO) build --locked -p neo-web --release --target $(WEB_TARGET) --target-dir "$(TARGET_DIR)"
	@mkdir -p "$(WEB_OUT)"
	cp "$(WEB_WASM)" neo-web/web/neo-web.js neo-web/web/neo-web.d.ts neo-web/web/index.html "$(WEB_OUT)/"
	@echo "$(GREEN)Light client ready in $(WEB_OUT): run 'make serve-web' and open the page$(NC)"

.PHONY: serve-web
serve-web:
	@echo "$(GREEN)Serving $(WEB_OUT) at http://127.0.0.1:8765 (Ctrl+C to stop)...$(NC)"
	"$(PYTHON)" -m http.server 8765 --bind 127.0.0.1 --directory "$(WEB_OUT)"

.PHONY: clean
clean:
	@echo "$(YELLOW)Cleaning build artifacts...$(NC)"
	$(CARGO) clean
	@echo "$(GREEN)Clean complete!$(NC)"

# Running targets
.PHONY: run
run: build-release
	@echo "$(GREEN)Starting Neo Node on MainNet...$(NC)"
	"$(RELEASE_DIR)/$(CLI_BIN)$(BIN_EXT)" $(MAINNET_ARGS)

.PHONY: run-release
run-release: build-release
	@echo "$(GREEN)Starting Neo Node (release)...$(NC)"
	"$(RELEASE_DIR)/$(CLI_BIN)$(BIN_EXT)" $(MAINNET_ARGS)

.PHONY: run-testnet
run-testnet: build
	@echo "$(GREEN)Starting Neo Node on TestNet...$(NC)"
	"$(DEBUG_DIR)/$(CLI_BIN)$(BIN_EXT)" $(TESTNET_ARGS)

.PHONY: run-mainnet
run-mainnet: build-release
	@echo "$(GREEN)Starting Neo Node on MainNet...$(NC)"
	"$(RELEASE_DIR)/$(CLI_BIN)$(BIN_EXT)" $(MAINNET_ARGS)

.PHONY: run-daemon
run-daemon: build
	@echo "$(GREEN)Starting Neo Node in daemon mode...$(NC)"
	mkdir -p Logs
	nohup "$(DEBUG_DIR)/$(CLI_BIN)$(BIN_EXT)" $(TESTNET_ARGS) > Logs/neo-daemon.log 2>&1 &
	@echo "$(GREEN)Daemon started; logs in Logs/neo-daemon.log$(NC)"

# Docker targets
.PHONY: docker
docker:
	@echo "$(GREEN)Building Docker image...$(NC)"
	$(DOCKER) build -t $(DOCKER_IMAGE):$(DOCKER_TAG) .
	@echo "$(GREEN)Docker image built: $(DOCKER_IMAGE):$(DOCKER_TAG)$(NC)"

.PHONY: docker-run
docker-run:
	@echo "$(GREEN)Running Docker container...$(NC)"
	$(DOCKER) run -d \
		--name neo-rust-node \
		-p 20333:20333 \
		-p 127.0.0.1:20332:20332 \
		-p 127.0.0.1:8080:8080 \
		-v $(PWD)/$(DATA_DIR):/data \
		$(DOCKER_IMAGE):$(DOCKER_TAG)
	@echo "$(GREEN)Container started: neo-rust-node$(NC)"

.PHONY: docker-stop
docker-stop:
	@echo "$(YELLOW)Stopping Docker container...$(NC)"
	$(DOCKER) stop neo-rust-node || true
	$(DOCKER) rm neo-rust-node || true
	@echo "$(GREEN)Container stopped$(NC)"

.PHONY: docker-logs
docker-logs:
	@echo "$(GREEN)Viewing Docker logs...$(NC)"
	$(DOCKER) logs -f neo-rust-node

.PHONY: docker-clean
docker-clean: docker-stop
	@echo "$(YELLOW)Removing Docker image...$(NC)"
	$(DOCKER) rmi $(DOCKER_IMAGE):$(DOCKER_TAG) || true
	@echo "$(GREEN)Docker image removed$(NC)"

# Development targets
.PHONY: test
test:
	@echo "$(GREEN)Running all tests...$(NC)"
	$(CARGO) test --locked --workspace

.PHONY: test-unit
test-unit:
	@echo "$(GREEN)Running unit tests...$(NC)"
	$(CARGO) test --locked --workspace --lib

.PHONY: test-integration
test-integration:
	@echo "$(GREEN)Running integration tests...$(NC)"
	$(CARGO) test --locked --workspace --test '*'

.PHONY: fmt
fmt:
	@echo "$(GREEN)Formatting code...$(NC)"
	$(CARGO) fmt --all

.PHONY: fmt-check
fmt-check:
	$(CARGO) fmt --all --check

.PHONY: clippy
clippy:
	@echo "$(GREEN)Running clippy...$(NC)"
	$(CARGO) clippy --locked --workspace --all-targets --profile test -- -D warnings

.PHONY: check
check:
	@echo "$(GREEN)Checking code...$(NC)"
	$(CARGO) check --locked --workspace --all-targets

.PHONY: doc
doc:
	@echo "$(GREEN)Generating documentation...$(NC)"
	$(CARGO) doc --workspace --no-deps --open

.PHONY: check-config
check-config:
	@echo "$(GREEN)Validating node configuration (no startup)...$(NC)"
	$(CARGO) run --locked -p neo-node -- --config "$(CONFIG)" --check-config

.PHONY: check-storage
check-storage:
	@echo "$(GREEN)Validating storage backend connectivity (no startup)...$(NC)"
	$(CARGO) run --locked -p neo-node -- --config "$(CONFIG)" --check-storage

.PHONY: check-all
check-all:
	@echo "$(GREEN)Running config and storage checks (no startup)...$(NC)"
	$(CARGO) run --locked -p neo-node -- --config "$(CONFIG)" --check-all

.PHONY: preflight
preflight:
	@echo "$(GREEN)Running preflight checks for built-in network profiles...$(NC)"
	$(CARGO) run --locked -p neo-node -- --network mainnet --check-all
	$(CARGO) run --locked -p neo-node -- --network testnet --check-all

# Database targets
.PHONY: db-clean
db-clean:
	@echo "The old blocks/state directories are obsolete. No files were removed." >&2
	@echo "Stop the node and verify a consistent backup before retiring any store." >&2
	@exit 1

.PHONY: db-backup
db-backup:
	@echo "$(GREEN)Writing a consistent backup of $(CONFIG) storage (the node must be stopped)...$(NC)"
	$(CARGO) run --locked -p neo-node --features full -- --config "$(CONFIG)" --backup-dir "$(BACKUP_DIR)/neo-node-$$(date +%Y%m%d-%H%M%S)"
	@echo "$(GREEN)Backup complete$(NC)"

.PHONY: db-restore
db-restore:
	@echo "$(GREEN)Restoring a consistent backup...$(NC)"
	@echo "Available backups:"
	@for d in "$(BACKUP_DIR)"/*/; do \
		[ -f "$$d/BACKUP_MANIFEST" ] && echo "  $$d" || true; \
	done
	@printf "Enter backup directory to restore: "; read -r backup || exit 1; \
	if [ -f "$$backup/BACKUP_MANIFEST" ]; then \
		bash scripts/restore-backup.sh "$$backup" || exit 1; \
		echo "$(GREEN)Restore complete$(NC)"; \
	else \
		echo "$(RED)Not a neo-rs backup (no BACKUP_MANIFEST): $$backup$(NC)" >&2; exit 1; \
	fi

# Consistent backup of a running node: scripts/backup-rocksdb.sh asks the
# admin console for a consistent snapshot of every open MDBX store. The node must run
# with --web and bearer access. Set NEO_ADMIN_TOKEN_FILE or NEO_ADMIN_TOKEN.
#
# Both backup targets write the same layout (one snapshot directory per store
# and a BACKUP_MANIFEST); db-backup needs `full`/`mdbx`, and
# db-restore puts either back in place.
.PHONY: backup-rocksdb
backup-rocksdb:
	@echo "$(GREEN)Requesting a storage backup from the admin console at $(ADMIN_URL)...$(NC)"
	bash scripts/backup-rocksdb.sh --admin-url "$(ADMIN_URL)" --target "$(BACKUP_DIR)/neo-node-$$(date +%Y%m%d-%H%M%S)"

# "make release" stages only executables. "make dist" uses the same explicit
# inputs and archive layout as the GitHub release. Never copy local profiles.
.PHONY: release
release:
	$(CARGO) build $(NODE_RELEASE_ARGS) --target "$(HOST_TARGET)" --target-dir "$(TARGET_DIR)"
	$(CARGO) build --locked --release -p neo-anvil -p neo-validator --target "$(HOST_TARGET)" --target-dir "$(TARGET_DIR)"
	@mkdir -p dist/bin
	@for tool in neo-node neo-anvil neo-validator; do \
		cp "$(DIST_BUILD_DIR)/$$tool$(BIN_EXT)" dist/bin/ || exit 1; \
	done

.PHONY: dist
dist: release
	@version=$$(dist/bin/neo-node$(BIN_EXT) --version) && \
		"$(PYTHON)" -I -B scripts/package_native.py --tag "v$${version#neo-node }" \
			--target "$(HOST_TARGET)" --bin-dir dist/bin

# Phony targets
.PHONY: all
all: build test

.PHONY: ci
ci: fmt-check check clippy test

# Convenience aliases for multi-word targets
.PHONY: testnet
testnet: run-testnet

# Docker Compose helpers (use .env/.env.example to configure)
.PHONY: compose-up
compose-up:
	@echo "$(GREEN)Starting docker-compose stack...$(NC)"
	docker compose up -d neo-node

.PHONY: compose-down
compose-down:
	@echo "$(YELLOW)Stopping docker-compose stack...$(NC)"
	docker compose down

.PHONY: compose-logs
compose-logs:
	@echo "$(GREEN)Tailing neo-node logs (Ctrl+C to exit)...$(NC)"
	docker compose logs -f neo-node

.PHONY: compose-ps
compose-ps:
	@echo "$(GREEN)Container status:$(NC)"
	docker compose ps

.PHONY: compose-monitor
compose-monitor:
	@echo "$(GREEN)Starting monitoring stack...$(NC)"
	@test -n "$(GRAFANA_ADMIN_PASSWORD)" -o -s monitoring/.env || { echo "export GRAFANA_ADMIN_PASSWORD or cp monitoring/.env.example monitoring/.env first"; exit 1; }
	docker compose -f monitoring/docker-compose.yml up -d
	@echo "Grafana: http://127.0.0.1:3000  Prometheus: http://127.0.0.1:9091  Alertmanager: http://127.0.0.1:9093"

.PHONY: compose-monitor-down
compose-monitor-down:
	@echo "$(YELLOW)Stopping monitoring stack...$(NC)"
	docker compose -f monitoring/docker-compose.yml down
