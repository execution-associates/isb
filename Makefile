# Tasks for working on isb.
#
# `make setup`, `check`, `test` and `build` build and run the code, so run them
# in a dev sandbox or a claude.ai cloud session (docs/contributing/index.md).
#
# The preview targets run on the host and only drive isb and tailscale;
# everything they build or install happens inside an isb VM (isb.yaml).
# `make preview` runs isb inside that VM and serves its web UI, with hot reload,
# on this host's tailnet over https. Brought up by an agent, the preview lives as
# long as that agent: when its process exits, the URL goes off and the VM stops
# (scripts/preview/tie.sh).
#
# The tailnet port is PREVIEW_PORT, 8510 by default; a second preview beside
# another session's takes another: `make preview PREVIEW_PORT=8511 USER=other`.
# Every browser is signed in as superadmin dev@dev.com, with no sign-in page;
# `make preview PREVIEW_AUTH=password` exercises the sign-in page instead.

.PHONY: setup check check-quick test build preview preview-ui preview-rebuild \
	preview-seed preview-logs preview-down readme-shots

# the toolchains and every package's dependencies
setup:
	scripts/setup.sh

# docs links, ratchet, fmt, clippy, tests, docs build
check:
	scripts/check.sh

# the same, stopping after clippy
check-quick:
	scripts/check.sh --quick

test:
	cargo test --workspace --locked

build:
	cargo build --workspace --locked

# create or update the preview VM and serve its UI on the tailnet
preview:
	scripts/preview/up.sh

# serve the existing preview VM's UI again, skipping provision and the isb build
preview-ui:
	scripts/preview/ui.sh

# rebuild isb in the preview VM and restart its daemon (the UI hot-reloads on its own)
preview-rebuild:
	isb exec -u root preview -- sudo -iu ubuntu bash /src/scripts/preview/build.sh
	isb exec -u root preview -- sudo -iu ubuntu env XDG_RUNTIME_DIR=/run/user/1000 systemctl --user restart isb.service

# make the preview's login, dev@dev.com / password, and a demo org
preview-seed:
	isb exec -u root preview -- sudo -iu ubuntu bash /src/scripts/preview/seed.sh
	@echo "sign in as dev@dev.com with password"

# follow the preview's daemon and vite logs
preview-logs:
	isb exec -u root preview -- journalctl --user-unit isb --user-unit isb-web -f

# stop serving the preview and delete its VM
preview-down:
	scripts/preview/down.sh

# retake the README's feature screenshots (docs/assets/readme) in the preview VM
readme-shots:
	scripts/readme-shots/run.sh
