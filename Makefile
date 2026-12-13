# Aether — accelerator-first fabric kernel
# `make qemu` is the guest demo. `make diligence-demo` is the host Path B clip.
# `make red-team` is the named-attack refuse clip.
# `make test` is host-side logic (includes diligence-demo).

TARGET      := x86_64-unknown-none
KERNEL_DIR  := kernel
USER_DIR    := user/init
PROBE_DIR   := user/probe
KERNEL_ELF  := $(KERNEL_DIR)/target/$(TARGET)/release/aether
INIT_ELF    := $(USER_DIR)/target/$(TARGET)/release/aether-init
PROBE_ELF   := $(PROBE_DIR)/target/$(TARGET)/release/aether-probe
BUILD       := build
KERNEL_BIN  := $(BUILD)/kernel.bin
LOADER_ELF  := $(BUILD)/aether.elf
INIT_BLOB   := $(BUILD)/init.elf
PROBE_BLOB  := $(BUILD)/probe.elf
QEMU        := qemu-system-x86_64
# Stock qemu64 often has no PCID (full-flush fallback). `+pcid,+invpcid`
# is the tagged-TLB path (`make qemu-pcid-ci`). `-pcid` forces fallback.
QEMU_CPU    := qemu64,+smep,+smap
QEMU_FLAGS  := -kernel $(LOADER_ELF) -serial stdio -display none \
               -no-reboot -no-shutdown -m 128M \
               -cpu $(QEMU_CPU) \
               -device isa-debug-exit,iobase=0xf4,iosize=0x04
# CI forces slide index 1 (16 MiB). Interactive `make qemu` may use
# rdrand/rdtsc when `-append` is omitted.
QEMU_CI_APPEND := -append kaslr=1

RV_TARGET   := riscv64gc-unknown-none-elf
RV_KERNEL   := $(KERNEL_DIR)/target/$(RV_TARGET)/release/aether
RV_ELF      := $(BUILD)/aether-riscv.elf
RV_INIT_ELF := $(USER_DIR)/target/$(RV_TARGET)/release/aether-init
RV_INIT_BLOB := $(BUILD)/init-riscv.elf
QEMU_RV     := qemu-system-riscv64
# Stock QEMU virt. SoftNPU stays the in-kernel BAR (path B); PLIC
# source 10 is UART0 THRE used as a software doorbell — no virtio-mmio
# -device. Extra harts stay parked.
QEMU_RV_FLAGS := -machine virt -cpu rv64 -m 128M -nographic \
                 -no-reboot -kernel $(RV_ELF)

AA_TARGET   := aarch64-unknown-none
AA_KERNEL   := $(KERNEL_DIR)/target/$(AA_TARGET)/release/aether
AA_ELF      := $(BUILD)/aether-aarch64.elf
AA_INIT_ELF := $(USER_DIR)/target/$(AA_TARGET)/release/aether-init
AA_INIT_BLOB := $(BUILD)/init-aarch64.elf
QEMU_AA     := qemu-system-aarch64
# QEMU virt, GICv2 + cortex-a72, PL011 UART on stdio. Semihosting is
# the clean exit path (Angel SYS_EXIT); CI greps EL0 /init + aspace.
QEMU_AA_FLAGS := -machine virt,gic-version=2 -cpu cortex-a72 -m 128M \
                 -nographic -no-reboot -nic none -kernel $(AA_ELF) \
                 -semihosting

.PHONY: all kernel kernel-riscv kernel-aarch64 loader user-init user-init-riscv \
        user-init-aarch64 user-probe \
        qemu qemu-riscv qemu-aarch64 \
        qemu-debug qemu-ci qemu-pcid-ci qemu-nopcid-ci \
        qemu-riscv-ci qemu-aarch64-ci qemu-smp qemu-smp-ci \
        qemu-blk qemu-blk-ci \
        accel-test qemu-accel qemu-accel-run \
        smmu-bringup partner-hello partner-hello-ci \
        diligence-demo red-team kv-fabric design-win-check design-win-standin \
        eval-run \
        mp-shim mp-shim-ci \
        test test-host target target-riscv target-aarch64 clean help

all: $(LOADER_ELF)

help:
	@echo "Aether targets:"
	@echo "  make test         - host unit tests + Soft SMMU scripts + diligence-demo + design-win-check + design-win-standin + partner-hello"
	@echo "  make qemu         - x86_64 /init + kernel, boot under QEMU"
	@echo "  make qemu-riscv   - RISC-V virt S-mode + U-mode /init + PLIC SoftNPU IRQ"
	@echo "  make qemu-aarch64 - aarch64 virt EL1 + EL0 /init (svc/eret) + GIC SoftNPU IRQ"
	@echo "  make qemu-ci      - x86_64 finite CI boot (mmap grow + HH + KASLR + PIE-reloc + identity-teardown + KPTI + PCID-or-fallback + COW + SMEP/SMAP + APIC SoftNPU IRQ + aspace greps; embedded ramfs)"
	@echo "  make qemu-blk     - x86_64 + virtio-blk AETHFS01 drive (seeds /init /probe)"
	@echo "  make qemu-blk-ci  - virtio-blk required; greps [blk] seed + SoftNPU /init"
	@echo "  make qemu-pcid-ci - request -cpu qemu64,+pcid,+invpcid (TCG cannot advertise PCID; KVM may print pcid ok)"
	@echo "  make qemu-nopcid-ci - force -cpu qemu64,-pcid (full-flush fallback)"
	@echo "  make qemu-smp     - x86_64 boot with -smp 2 (INIT-SIPI smoke)"
	@echo "  make qemu-smp-ci  - SMP smoke; greps AP online + work-steal + fabric"
	@echo "  make qemu-riscv-ci - RISC-V CI boot; greps U-mode /init + PLIC SoftNPU + fabric"
	@echo "  make qemu-aarch64-ci - aarch64 CI boot; greps EL0 /init + GIC SoftNPU + fabric"
	@echo "  make accel-test   - path-A QEMU device model + Soft-SMMU IOVA / wrong-SID (host; no QEMU rebuild)"
	@echo "  make qemu-accel   - accel-test + path_a tests; if QEMU_ACCEL is set, boot with -device aether-accel"
	@echo "  make smmu-bringup - Soft SMMU dump/replay kit (JSONL + golden + host tests)"
	@echo "  make diligence-demo - host Path B partner clip (no QEMU; greps golden lines)"
	@echo "  make red-team     - host diligence clip: named attacks refused (scripted stdout)"
	@echo "  make kv-fabric    - host KV-grant clip: prefill hands decode a 32-byte capability (not a copy)"
	@echo "  make design-win-check - admit a filled DESIGN_WIN worksheet (no QEMU; no pipes)"
	@echo "  make design-win-standin - admit the IREE HAL research stand-in (not a partner)"
	@echo "  make eval-run     - host partner eval JSON (milli BW + named refusals; not a customer)"
	@echo "  make partner-hello - host IreeHalCmd leave-behind (no QEMU rebuild)"
	@echo "  make mp-shim       - MicroPerceptron-shaped thin IreeHalCmd consumer (research sketch; no QEMU)"
	@echo "  make verify       - one-command reproduce: host tests + clips + error coverage vs SCOREBOARD"
	@echo "  make clean"

target:
	rustup target add $(TARGET)

target-riscv:
	rustup target add $(RV_TARGET)

target-aarch64:
	rustup target add $(AA_TARGET)

test: test-host

test-host:
	cargo test --workspace
	python3 scripts/smmu_replay.py --check
	python3 scripts/smmu_dump.py --check
	$(MAKE) diligence-demo
	$(MAKE) design-win-check
	$(MAKE) design-win-standin
	$(MAKE) partner-hello-ci
	$(MAKE) mp-shim-ci

# Partner one-command: host clips only. No QEMU rebuild. Soft SMMU is
# software. Path B canonical. Golden needles in
# examples/diligence-demo/expected.txt (CI greps the same file).
# Alias: `cargo diligence-demo`.
DILIGENCE_EXPECT := examples/diligence-demo/expected.txt
DILIGENCE_LOG := $(BUILD)/diligence-demo.log

diligence-demo:
	mkdir -p $(BUILD)
	rm -f $(DILIGENCE_LOG)
	cargo run -p aether-diligence-demo --quiet --bin diligence-demo \
		> $(DILIGENCE_LOG)
	cat $(DILIGENCE_LOG)
	@missing=0; \
	while IFS= read -r needle || [ -n "$$needle" ]; do \
		case "$$needle" in \
			''|\#*) continue ;; \
		esac; \
		if ! grep -F -q -- "$$needle" $(DILIGENCE_LOG); then \
			echo "diligence-demo: missing golden line: $$needle"; \
			missing=1; \
		fi; \
	done < $(DILIGENCE_EXPECT); \
	if [ $$missing -ne 0 ]; then \
		echo "diligence-demo: golden grep failed"; \
		exit 1; \
	fi; \
	echo "diligence-demo: host Path B golden lines ok"

# Host sell-path: named attacks the kernel already refuses. Reuses
# blast / blast-hops / blast-nodes / bank-color / uncolored-compute / foreign-tenant-color / qos-credits / fence-not-ready / outside-slice / typed-window-sid / silent-remote / hbm-bw / xqueue-sid-override / set-sid-unbound / submit-sid / sid-budget / stage2-fault / softnoi-exhausted / softnoi-unbound / hodge-harmonic-tree / hodge-curl-tree / hodge-quota / hodge-class-unauthorized / SoftCmdFirewall / firewall-ident-pa / greenctx-overcommit / greenctx-unbound / greenctx-exhausted / greenctx-busy / smmu-overlap / smmu-not-mapped / smmu-wrong-stream / smmu-cross-tenant / smmu-stream-abort / set-sid-cross-tenant / softcct-incorrect-elision / softcct-credit-exhausted / chipsync-unbound / softnoi-ring-exhausted / opinject-stale-version / opinject-oob / opinject-not-running / opinject-busy / opinject-unknown-slot / opinject-bad-arg / smmu-bad-range / smmu-table-full / smmu-ssid-abort / smmu-window-full / smmu-unmap-cross-tenant / cut-not-bound / cut-conductance / cut-empty-part / cut-unbalanced / cut-too-large / cut-no-cut / cut-unknown-vertex / accel-shape-overflow / accel-unsupported-dtype / accel-bad-op / accel-not-found / arena-bad-align / arena-unknown-bank / opkernel-fabric / tenant-fuzz / SoftSFI / SoftNoI-IS / PASID clips.
# CI greps the [redteam] proof lines. Not a QEMU guest.
REDTEAM_LOG := $(BUILD)/redteam.log

red-team:
	mkdir -p $(BUILD)
	rm -f $(REDTEAM_LOG)
	cargo run --locked -p aether-redteam --release > $(REDTEAM_LOG)
	cat $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=wrong-sid-crosscut result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=softcmdfirewall result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=softsfi-oob result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=softsfi-bad-insn result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=softnoi-is result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=pasid-stale result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=blast-hops result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=blast-nodes result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=bank-color result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=uncolored-compute result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=foreign-tenant-color result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=qos-credits result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=fence-not-ready result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=outside-slice result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=arena-not-owner result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=arena-limit-leak result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=user-copy-straddle result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=map-user-phys result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=typed-window-sid result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=silent-remote result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=space-not-mappable result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=hbm-bw result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=xqueue-sid-override result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=set-sid-unbound result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=submit-sid result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=sid-budget result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=stage2-fault result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=softnoi-exhausted result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=kv-insufficient-rights result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=kv-seq-mismatch result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=kv-wrong-stream result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=kv-bad-grant result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=softnoi-unbound result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=hodge-harmonic-tree result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=hodge-curl-tree result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=hodge-quota result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=fabric-queue-full result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=fabric-payload-too-large result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=fabric-too-many-caps result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=fabric-endpoint-limit result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=fabric-slot-exhaust result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=fabric-stale-endpoint result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=fabric-recv-foreign result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=fabric-send-no-cap result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=fabric-quota-drain result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=fdt-bad-magic result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=fdt-truncated result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=fdt-bad-version result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=fdt-too-large result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=fdt-bad-offset result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=fdt-bad-token result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=fdt-bad-string result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=fdt-too-deep result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=fdt-bad-cells result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=fdt-bad-region result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=fdt-no-memory result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=fdt-too-many-regions result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=hodge-class-unauthorized result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=opkernel-class-mismatch result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=opkernel-fabric result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=firewall-ident-pa result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=greenctx-overcommit result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=greenctx-unbound result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=greenctx-exhausted result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=greenctx-busy result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=smmu-overlap result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=smmu-not-mapped result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=smmu-wrong-stream result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=smmu-cross-tenant result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=smmu-stream-abort result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=set-sid-cross-tenant result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=softcct-incorrect-elision result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=softcct-credit-exhausted result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=chipsync-unbound result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=softnoi-ring-exhausted result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=opinject-stale-version result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=opinject-oob result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=opinject-not-running result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=opinject-busy result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=opinject-unknown-slot result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=opinject-bad-arg result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=smmu-bad-range result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=smmu-table-full result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=smmu-ssid-abort result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=smmu-window-full result=refused" $(REDTEAM_LOG)
	grep -F -q "[redteam] attack=smmu-unmap-cross-tenant result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=cut-not-bound result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=cut-conductance result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=cut-empty-part result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=cut-unbalanced result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=cut-too-large result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=accel-shape-overflow result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=accel-unsupported-dtype result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=accel-bad-op result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=accel-not-found result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=cut-no-cut result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=cut-unknown-vertex result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=arena-bad-align result=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] attack=arena-unknown-bank result=refused" $(REDTEAM_LOG)
	grep -F -q "[redteam] attack=tenant-fuzz result=refused" $(REDTEAM_LOG)
	grep -F -q " escapes=0 " $(REDTEAM_LOG)
	grep -F -x -q "[redteam] fabric-class admit/refuse" $(REDTEAM_LOG)
	grep -F -x -q "[redteam] ATOMIC_ADD accept/reject" $(REDTEAM_LOG)
	grep -F -x -q "[softsfi] tensor=refused" $(REDTEAM_LOG)
	grep -F -x -q "[softsfi] heap=refused" $(REDTEAM_LOG)
	grep -F -x -q "[softsfi] unknown=refused" $(REDTEAM_LOG)
	grep -F -x -q "[softsfi] unknown-base=refused" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] what this is not: confidential GPU; not HW MIG; Soft SMMU is software" $(REDTEAM_LOG)
	grep -q "\\[redteam\\] sealed" $(REDTEAM_LOG)
	@echo "red-team: named attacks refused (host clip)"

# Disaggregated prefill/decode: the fabric carries a 32-byte KV grant.
# Weights stay resident. Toy bytes. Soft SMMU is software.
# Not NVLink, not CUDA, not MIG, not measured TTFT.
KV_LOG := $(BUILD)/kv-fabric.log

kv-fabric:
	mkdir -p $(BUILD)
	rm -f $(KV_LOG)
	cargo run -p aether-kv-fabric --quiet --bin aether-kv-fabric \
		> $(KV_LOG)
	cat $(KV_LOG)
	grep -q "\\[kv\\] handoff read-only seq=1 layers=0..4 tokens=0..128" $(KV_LOG)
	grep -q "\\[kv\\] fabric-bytes=32 copy-bytes=131072 weights-stay=8388608" $(KV_LOG)
	grep -q "\\[kv\\] attack=forge result=refused" $(KV_LOG)
	grep -q "\\[kv\\] attack=write result=refused" $(KV_LOG)
	grep -q "\\[kv\\] attack=regrant result=refused" $(KV_LOG)
	grep -q "\\[kv\\] attack=weights result=refused" $(KV_LOG)
	grep -q "\\[kv\\] attack=oob result=refused" $(KV_LOG)
	grep -q "\\[kv\\] attack=wrong-sid result=refused" $(KV_LOG)
	grep -q "\\[kv\\] attack=revoke result=refused" $(KV_LOG)
	grep -q "\\[kv\\] deadline-miss seq=1 neighbor=live" $(KV_LOG)
	grep -q "\\[kv\\] dma decode-writable=false" $(KV_LOG)
	grep -q "\\[kv\\] not-nvlink not-cuda not-mig soft-smmu=software" $(KV_LOG)
	@echo "kv-fabric: grant record moved, KV and weights stayed"

# Filled DESIGN_WIN worksheet. One cargo run, no pipes, no pipefail
# (POSIX /bin/sh on Ubuntu Make). Same as `cargo run -p aether-design-win-check`.
design-win-check:
	cargo run -p aether-design-win-check --quiet --bin design-win-check

# IREE HAL research stand-in (public nouns already frozen on IreeHalCmd).
# Not a signed vendor. Same checker, extra path argument. No pipes.
DESIGN_WIN_STANDIN := docs/design-win/iree-hal-standin.toml

design-win-standin:
	cargo run -p aether-design-win-check --quiet --bin design-win-check -- $(DESIGN_WIN_STANDIN)

# Host partner evaluation. One Soft-CP / SoftGreenCtx memcpy (integer milli)
# plus named refusals. JSON is the record. Not hardware, not a customer,
# not a MIG comparison. Field map: docs/business/EVAL_RUN.md.
EVAL_JSON := $(BUILD)/eval-run.json

eval-run:
	mkdir -p $(BUILD)
	cargo run --locked --quiet -p aether-eval-run -- --json $(EVAL_JSON) \
		> $(BUILD)/eval-run.stdout
	cat $(BUILD)/eval-run.stdout
	grep -F -q '"passed": true' $(EVAL_JSON)
	grep -F -q '"name": "smmu-unmap-cross-tenant"' $(EVAL_JSON)
	grep -F -q '"name": "smmu-wrong-stream"' $(EVAL_JSON)
	grep -F -q '"name": "softcmdfirewall"' $(EVAL_JSON)
	grep -F -q 'no hardware SMMU' $(EVAL_JSON)
	grep -F -q 'no customer' $(EVAL_JSON)
	grep -F -q 'no performance superiority versus MIG' $(EVAL_JSON)
	@echo "eval-run: host report $(EVAL_JSON)"

# Partner leave-behind: frozen IreeHalCmd on the host. No QEMU rebuild.
# Path B stays the canonical guest demo (stock make qemu).
partner-hello:
	cargo run -p aether-partner-hello

partner-hello-ci:
	mkdir -p $(BUILD)
	cargo run -p aether-partner-hello > $(BUILD)/partner-hello.log
	cat $(BUILD)/partner-hello.log
	grep -Fq "magic=0xAE7E1EE1 size=96 backend=4 executable=0x0001EE00 ssid=2" $(BUILD)/partner-hello.log
	grep -Fq "golden matmul [19, 22, 43, 50] ok" $(BUILD)/partner-hello.log
	grep -Fq "bad executable 0xDEAD refused" $(BUILD)/partner-hello.log
	grep -Fq "path B remains canonical" $(BUILD)/partner-hello.log
	grep -Fq "does not rebuild QEMU" $(BUILD)/partner-hello.log
	grep -Fq "[partner-hello] ok" $(BUILD)/partner-hello.log
	@echo "partner-hello-ci: frozen IreeHalCmd + bad-exec refuse ok"

# MicroPerceptron-shaped thin consumer. Inspiration name only.
# Secondary to aether-pjrt. Not a full port. No QEMU rebuild.
# POSIX /bin/sh — no pipefail, no pipes.
MP_SHIM_LOG := $(BUILD)/mp-shim.log

mp-shim:
	cargo run -p aether-mp-shim

mp-shim-ci:
	mkdir -p $(BUILD)
	cargo run -p aether-mp-shim > $(MP_SHIM_LOG)
	cat $(MP_SHIM_LOG)
	grep -Fq "magic=0xAE7E1EE1 size=96 backend=4 executable=0x0001EE00 ssid=2" $(MP_SHIM_LOG)
	grep -Fq "matmul 2x2 -> [19, 22, 43, 50]" $(MP_SHIM_LOG)
	grep -Fq "wave 2x2+bias -> [11, 22, 13, 24]" $(MP_SHIM_LOG)
	grep -Fq "mul 2x2 -> [12, 21, 32, 45]" $(MP_SHIM_LOG)
	grep -Fq "max 2x2 -> [5, 8, -1, 9]" $(MP_SHIM_LOG)
	grep -Fq "memcpy host-copy [9, 8, 7, 6] (not a v1 TRANSFER packet)" $(MP_SHIM_LOG)
	grep -Fq "bad executable 0xDEAD refused" $(MP_SHIM_LOG)
	grep -Fq "soft-cp path firewall" $(MP_SHIM_LOG)
	grep -Fq "path B remains canonical" $(MP_SHIM_LOG)
	grep -Fq "[mp-shim] ok" $(MP_SHIM_LOG)
	@echo "mp-shim-ci: thin MP-shaped IreeHalCmd consumer (matmul/wave/mul/max) + firewall ok"

# Optional M2 leave-behind: software-table dump/replay. Not a Soft-SMMU redo.
smmu-bringup:
	python3 scripts/smmu_replay.py --check
	python3 scripts/smmu_dump.py --check
	cargo test -p aether-core --lib smmu_bringup
	cargo test -p aether-drivers --lib fakecp -- bringup

# Path A: portable BAR + SoftNPU I32 model + Soft-SMMU IOVA proof. No QEMU headers.
ACCEL_TEST := $(BUILD)/aether-accel-test
ACCEL_CC   := $(CC)

$(ACCEL_TEST): qemu/aether_accel.c qemu/aether_accel_test.c qemu/aether_accel.h
	mkdir -p $(BUILD)
	$(ACCEL_CC) -std=c11 -Wall -Wextra -Werror -O2 -I qemu \
		-o $@ qemu/aether_accel.c qemu/aether_accel_test.c

accel-test: $(ACCEL_TEST)
	$(ACCEL_TEST)

# Stock make qemu stays path B. Path A attaches only when a patched
# qemu-system-x86_64 is named in QEMU_ACCEL (see qemu/README.md).
# Host IOVA proof (C + Rust) always runs; CI does not rebuild QEMU.
qemu-accel: accel-test
	cargo test -p aether-drivers --lib path_a
	@if [ -z "$(QEMU_ACCEL)" ]; then \
		echo "qemu-accel: path-A Soft-SMMU IOVA proof ok (host). Stock make qemu stays path B."; \
		echo "qemu-accel: set QEMU_ACCEL=/path/to/patched/qemu-system-x86_64 to attach -device aether-accel."; \
		echo "qemu-accel: build steps are in qemu/README.md (optional; not a CI QEMU rebuild)."; \
		echo "qemu-accel: guest PCI bind is not required for this IOVA proof."; \
	else \
		$(MAKE) qemu-accel-run QEMU_ACCEL=$(QEMU_ACCEL); \
	fi

qemu-accel-run: $(LOADER_ELF) accel-test
	@if [ -z "$(QEMU_ACCEL)" ]; then \
		echo "qemu-accel-run: QEMU_ACCEL is empty"; \
		exit 2; \
	fi
	@if ! "$(QEMU_ACCEL)" -device help 2>/dev/null | grep -q aether-accel; then \
		echo "qemu-accel-run: $(QEMU_ACCEL) does not list -device aether-accel"; \
		echo "qemu-accel-run: see qemu/README.md (install-into-qemu.sh)"; \
		exit 1; \
	fi
	mkdir -p $(BUILD)
	rm -f $(BUILD)/qemu-accel-serial.log
	set +e; \
	timeout --signal=KILL 45s $(QEMU_ACCEL) $(QEMU_FLAGS) -device aether-accel $(QEMU_CI_APPEND) \
		> $(BUILD)/qemu-accel-serial.log 2>&1; \
	ec=$$?; \
	set -e; \
	cat $(BUILD)/qemu-accel-serial.log; \
	if { [ $$ec -eq 0 ] || [ $$ec -eq 1 ]; } \
	   && grep -q "\\[mm\\] identity teardown ok" $(BUILD)/qemu-accel-serial.log \
	   && grep -q "\\[mm\\] kpti ok" $(BUILD)/qemu-accel-serial.log \
	   && grep -q "\\[mm\\] mmap grow" $(BUILD)/qemu-accel-serial.log \
	   && grep -q "\\[accel\\] SoftNPU F32/F16 soft-float" $(BUILD)/qemu-accel-serial.log \
	   && grep -q "FABRIC IPC + TENSOR ARENA + ACCEL JOB COMPLETE" $(BUILD)/qemu-accel-serial.log; then \
		echo "qemu-accel: path-A -device present; path-B SoftNPU /init still ok (qemu exit $$ec)"; \
		exit 0; \
	fi; \
	echo "qemu-accel: guest demo missing or device broke path B (qemu exit $$ec)"; \
	exit 1

user-init: target $(INIT_BLOB)
user-probe: target $(PROBE_BLOB)

$(INIT_BLOB): $(USER_DIR)/src/main.rs $(USER_DIR)/user.ld $(USER_DIR)/Cargo.toml
	mkdir -p $(BUILD)
	cd $(USER_DIR) && cargo build --release --target $(TARGET)
	cp $(INIT_ELF) $(INIT_BLOB)
	@echo "init.elf $$(wc -c < $(INIT_BLOB)) bytes (static non-PIE ELF64)"

$(PROBE_BLOB): $(PROBE_DIR)/src/main.rs $(PROBE_DIR)/user.ld $(PROBE_DIR)/Cargo.toml
	mkdir -p $(BUILD)
	cd $(PROBE_DIR) && cargo build --release --target $(TARGET)
	cp $(PROBE_ELF) $(PROBE_BLOB)
	@echo "probe.elf $$(wc -c < $(PROBE_BLOB)) bytes (static non-PIE ELF64)"

kernel: target $(INIT_BLOB) $(PROBE_BLOB)
	cd $(KERNEL_DIR) && cargo build --release --target $(TARGET)
	@touch $(KERNEL_ELF)

$(KERNEL_ELF): kernel

$(KERNEL_BIN): $(KERNEL_ELF) scripts/pack_kernel_relocs.py
	mkdir -p $(BUILD)
	objcopy -O binary $(KERNEL_ELF) $(KERNEL_BIN)
	python3 scripts/pack_kernel_relocs.py $(KERNEL_ELF) $(KERNEL_BIN)
	@sz=$$(wc -c < $(KERNEL_BIN)); \
	if [ $$sz -gt 16777216 ]; then \
		echo "kernel.bin $$sz bytes — HH VMA gap? objcopy produced a huge image"; \
		exit 1; \
	fi
	@echo "kernel.bin $$(wc -c < $(KERNEL_BIN)) bytes (PIE + .rela.dyn trailer)"

$(BUILD)/trampoline.o: boot/x86_64/trampoline.S $(KERNEL_BIN) boot/x86_64/trampoline.ld
	as --32 -o $@ boot/x86_64/trampoline.S

$(LOADER_ELF): $(BUILD)/trampoline.o boot/x86_64/trampoline.ld
	ld -m elf_i386 -T boot/x86_64/trampoline.ld -o $(LOADER_ELF) $(BUILD)/trampoline.o
	@echo "loader $$(wc -c < $(LOADER_ELF)) bytes"

# isa-debug-exit: write 0 → qemu status 1. Treat that as a clean demo.
qemu: $(LOADER_ELF)
	$(QEMU) $(QEMU_FLAGS); \
	ec=$$?; \
	if [ $$ec -eq 0 ] || [ $$ec -eq 1 ]; then exit 0; else exit $$ec; fi

# CI: same success semantics, but fail the job if the guest hangs.
qemu-ci: $(LOADER_ELF)
	mkdir -p $(BUILD)
	rm -f $(BUILD)/qemu-serial.log
	set +e; \
	timeout --signal=KILL 45s $(QEMU) $(QEMU_FLAGS) $(QEMU_CI_APPEND) \
		> $(BUILD)/qemu-serial.log 2>&1; \
	ec=$$?; \
	set -e; \
	cat $(BUILD)/qemu-serial.log; \
	if { [ $$ec -eq 0 ] || [ $$ec -eq 1 ]; } \
	   && grep -q "\\[mm\\] mmap: multiboot1" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[mm\\] frames mmap clip=16MiB cap=128MiB" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[mm\\] SMEP+SMAP" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[mm\\] kaslr slide=0x1000000" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[mm\\] pie reloc n=" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[mm\\] kaslr unused alias unmapped" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[mm\\] higher-half ok" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[mm\\] identity teardown ok" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[mm\\] aspace isolate ok" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[mm\\] kpti ok" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[mm\\] pcid" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[mm\\] cow ok" $(BUILD)/qemu-serial.log \
	   && grep -qF "[mm] cow private page-table ownership recorded" $(BUILD)/qemu-serial.log \
	   && grep -qF "[mm] cow template root references recorded" $(BUILD)/qemu-serial.log \
	   && grep -qF "[mm] cow private frame ownership recorded" $(BUILD)/qemu-serial.log \
	   && grep -qF "[mm] cow template reference detached after private copy" $(BUILD)/qemu-serial.log \
	   && grep -qF "[mm] cow ownership refusal preserves mappings and frame count" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[init\\] cow write ok" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[probe\\] cow still template" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[cdt\\] revoke descendants ok" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[blast\\] tenant A=1 B=2" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[blast\\] SpectralCut CrossCut refuse" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[blast\\] Soft SMMU wrong SID abort" $(BUILD)/qemu-serial.log \
	   && grep -qF "[boot] init DMA ready (probe + full user-image pin)" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[blast\\] two-tenant blast radius sealed" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[sid\\] SET_SID-at-submit two tenants" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[sid\\] Soft SMMU refuse until submit SID" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[sid\\] two-SID Host1x-shaped submit sealed" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[chipsync\\] package fences=" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[chipsync\\] two-chiplet producer/consumer scoped timelines sealed" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[softcct\\] package fences=" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[softcct\\] two-chiplet producer/consumer elision sealed" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[firewall\\] copy-then-validate race sealed" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[greenctx\\] SM/WQ pool split 70/30" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[greenctx\\] two-queue SoftGreenCtx sealed" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[softsfi\\] in-bounds+atomic accept / OOB+tensor reject" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[softsfi\\] tensor=refused" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[softsfi\\] heap=refused" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[softsfi\\] unknown=refused" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[softsfi\\] unknown-base=refused" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[softsfi\\] two-tenant SFI+SID sandbox sealed" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[sva\\] bind mm↔ssid DMA VA" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[sva\\] mm↔ssid Soft-SMMU SVA sealed" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[opinject\\] resident worker + hot-add sealed" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[softnoi\\] solo vs concurrent IS=" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[softnoi\\] two-tenant fake NoI admit/refuse sealed" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[sparsify\\] below-threshold DROP" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[fence\\] timeline seq#" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[accel\\] SoftNPU F32/F16 soft-float" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[window\\] TypedWindow" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[probe\\] ring-3 /probe" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[ramfs\\] seed embedded" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[ramfs\\] open /init ok" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[init\\] clone ok (shared aspace)" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[init\\] user-thread share-aspace" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[mm\\] mmap grow" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[init\\] wide syscall arguments refused" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[init\\] mmap grow ok" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[init\\] older arena capability survives allocation" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[init\\] tracked unmap refusal preserves pin" $(BUILD)/qemu-serial.log \
	   && grep -qF "[init] multiple DMA pins independently unmapped" $(BUILD)/qemu-serial.log \
	   && grep -qF "[init] clone shares DMA pin authority" $(BUILD)/qemu-serial.log \
	   && grep -qF "[init] blocked IPC delivers once and reports copy faults" $(BUILD)/qemu-serial.log \
	   && grep -qF "[init] blocked accel consumes once and reports copy faults" $(BUILD)/qemu-serial.log \
	   && grep -qF "[init] accel backpressure preserves result and retries" $(BUILD)/qemu-serial.log \
	   && grep -qF "[init] endpoint grant refuses invalid targets and authority" $(BUILD)/qemu-serial.log \
	   && grep -qF "[init] endpoint revocation refuses invalid authority and flags" $(BUILD)/qemu-serial.log \
	   && grep -qF "[init] endpoint close invalidates handles" $(BUILD)/qemu-serial.log \
	   && grep -qF "[init] clone thread exit preserves parent and quarantines tids" $(BUILD)/qemu-serial.log \
	   && grep -qF "[init] retired thread slots reused with fresh tids; parent alive" $(BUILD)/qemu-serial.log \
	   && grep -qF "[init] illegal-instruction clone retired; parent alive" $(BUILD)/qemu-serial.log \
	   && grep -qF "[init] read/write/execute fault clones retired; parent alive" $(BUILD)/qemu-serial.log \
	   && grep -qF "[mm] initial private page-table ownership recorded" $(BUILD)/qemu-serial.log \
	   && grep -qF "[mm] boot image reservation ownership recorded" $(BUILD)/qemu-serial.log \
	   && grep -qF "[mm] mmap ownership recorded before commit" $(BUILD)/qemu-serial.log \
	   && grep -qF "[fault] retired user illegal-instruction thread" $(BUILD)/qemu-serial.log \
	   && grep -qF "[init] clone refuses unmapped windows before allocating tids" $(BUILD)/qemu-serial.log \
	   && grep -qF "[mm] mmap rollback preserves mappings and frame count" $(BUILD)/qemu-serial.log \
	   && grep -qF "[boot] ELF load preflight ok (native machine, file-backed entry, disjoint loads)" $(BUILD)/qemu-serial.log \
	   && grep -qF "[mm] private aspace allocation rollback preserves frame count" $(BUILD)/qemu-serial.log \
	   && grep -qF "[boot] ELF reservation rollback preserves frame count" $(BUILD)/qemu-serial.log \
	   && test "$$(grep -cF "[sched] retired shared-root user thread" $(BUILD)/qemu-serial.log)" -ge 2 \
	   && grep -qF "[accel] completion cached until wait" $(BUILD)/qemu-serial.log \
	   && grep -qF "[accel] consumed completion for one blocked waiter" $(BUILD)/qemu-serial.log \
	   && grep -qF "[ipc] queued message completed one blocked receive" $(BUILD)/qemu-serial.log \
	   && grep -qF "[probe] bootstrap capabilities refused across roots" $(BUILD)/qemu-serial.log \
	   && grep -qF "[probe] private cap space IPC ok" $(BUILD)/qemu-serial.log \
	   && grep -qF "[init] endpoint grant reaches separate root with WRITE only" $(BUILD)/qemu-serial.log \
	   && grep -qF "[init] revoked blocked receiver and reused target slot" $(BUILD)/qemu-serial.log \
	   && grep -qF "[probe] endpoint close cancels receive and preserves private IPC" $(BUILD)/qemu-serial.log \
	   && grep -qF "[ipc] endpoint close returned NoCap to receivers" $(BUILD)/qemu-serial.log \
	   && grep -qF "[probe] revoked blocked receive returns NoCap" $(BUILD)/qemu-serial.log \
	   && grep -qF "[ipc] revoked receive authority returned NoCap" $(BUILD)/qemu-serial.log \
	   && grep -qF "[init] straddle read: <AAAAAAAAAAAAAAAABBBBBBBBBBBBBBBB>" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[init\\] user copy straddle ok (per-page; unmapped tail refused)" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[init\\] attack=map-user-phys refused (phys from arena cap only)" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[boot\\] APIC SoftNPU doorbell = self-IPI vec 49" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[apic\\] claim vec=49 SoftNPU used-ring" $(BUILD)/qemu-serial.log \
	   && grep -q "\\[accel\\] used-ring IRQ job#" $(BUILD)/qemu-serial.log \
	   && grep -q "FABRIC IPC + TENSOR ARENA + ACCEL JOB COMPLETE" $(BUILD)/qemu-serial.log; then \
		echo "qemu-ci: /init + ramfs embedded + clone + mmap grow + HH + KASLR + PIE-reloc + identity-teardown + KPTI + PCID + COW + SMEP/SMAP + APIC SoftNPU IRQ + per-task PML4 + CDT ok (qemu exit $$ec)"; \
		exit 0; \
	fi; \
	echo "qemu-ci: demo/aspace banner missing or bad exit (qemu exit $$ec)"; \
	exit 1

# Request the tagged-TLB path. Last `-cpu` wins over QEMU_FLAGS.
# TCG (GitHub Actions, stock `make qemu`) cannot advertise PCID/INVPCID
# and prints a warning; the guest must take `[mm] pcid fallback`.
# KVM / a future TCG that implements PCID should print `[mm] pcid ok`.
qemu-pcid-ci: $(LOADER_ELF)
	mkdir -p $(BUILD)
	rm -f $(BUILD)/qemu-pcid-serial.log
	set +e; \
	timeout --signal=KILL 45s $(QEMU) $(QEMU_FLAGS) -cpu $(QEMU_CPU),+pcid,+invpcid $(QEMU_CI_APPEND) \
		> $(BUILD)/qemu-pcid-serial.log 2>&1; \
	ec=$$?; \
	set -e; \
	cat $(BUILD)/qemu-pcid-serial.log; \
	if { [ $$ec -eq 0 ] || [ $$ec -eq 1 ]; } \
	   && grep -q "\\[mm\\] kpti ok" $(BUILD)/qemu-pcid-serial.log \
	   && grep -q "\\[mm\\] cow ok" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[mm] cow private page-table ownership recorded" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[mm] cow template root references recorded" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[mm] cow private frame ownership recorded" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[mm] cow template reference detached after private copy" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[mm] cow ownership refusal preserves mappings and frame count" $(BUILD)/qemu-pcid-serial.log \
	   && grep -q "\\[init\\] clone ok (shared aspace)" $(BUILD)/qemu-pcid-serial.log \
	   && grep -q "\\[init\\] wide syscall arguments refused" $(BUILD)/qemu-pcid-serial.log \
	   && grep -q "\\[init\\] mmap grow ok" $(BUILD)/qemu-pcid-serial.log \
	   && grep -q "\\[init\\] older arena capability survives allocation" $(BUILD)/qemu-pcid-serial.log \
	   && grep -q "\\[init\\] tracked unmap refusal preserves pin" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[init] multiple DMA pins independently unmapped" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[init] clone shares DMA pin authority" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[init] blocked IPC delivers once and reports copy faults" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[init] blocked accel consumes once and reports copy faults" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[init] accel backpressure preserves result and retries" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[init] endpoint grant refuses invalid targets and authority" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[init] endpoint revocation refuses invalid authority and flags" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[init] endpoint close invalidates handles" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[init] clone thread exit preserves parent and quarantines tids" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[init] retired thread slots reused with fresh tids; parent alive" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[init] illegal-instruction clone retired; parent alive" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[init] read/write/execute fault clones retired; parent alive" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[mm] initial private page-table ownership recorded" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[mm] boot image reservation ownership recorded" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[mm] mmap ownership recorded before commit" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[fault] retired user illegal-instruction thread" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[init] clone refuses unmapped windows before allocating tids" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[mm] mmap rollback preserves mappings and frame count" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[boot] ELF load preflight ok (native machine, file-backed entry, disjoint loads)" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[mm] private aspace allocation rollback preserves frame count" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[boot] ELF reservation rollback preserves frame count" $(BUILD)/qemu-pcid-serial.log \
	   && test "$$(grep -cF "[sched] retired shared-root user thread" $(BUILD)/qemu-pcid-serial.log)" -ge 2 \
	   && grep -qF "[accel] completion cached until wait" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[accel] consumed completion for one blocked waiter" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[ipc] queued message completed one blocked receive" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[probe] bootstrap capabilities refused across roots" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[probe] private cap space IPC ok" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[init] endpoint grant reaches separate root with WRITE only" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[init] revoked blocked receiver and reused target slot" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[probe] endpoint close cancels receive and preserves private IPC" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[ipc] endpoint close returned NoCap to receivers" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[probe] revoked blocked receive returns NoCap" $(BUILD)/qemu-pcid-serial.log \
	   && grep -qF "[ipc] revoked receive authority returned NoCap" $(BUILD)/qemu-pcid-serial.log \
	   && grep -q "\\[blast\\] two-tenant blast radius sealed" $(BUILD)/qemu-pcid-serial.log \
	   && grep -q "\\[sid\\] two-SID Host1x-shaped submit sealed" $(BUILD)/qemu-pcid-serial.log \
	   && grep -q "\\[chipsync\\] two-chiplet producer/consumer scoped timelines sealed" $(BUILD)/qemu-pcid-serial.log \
	   && grep -q "\\[softcct\\] two-chiplet producer/consumer elision sealed" $(BUILD)/qemu-pcid-serial.log \
	   && grep -q "\\[firewall\\] copy-then-validate race sealed" $(BUILD)/qemu-pcid-serial.log \
	   && grep -q "\\[greenctx\\] two-queue SoftGreenCtx sealed" $(BUILD)/qemu-pcid-serial.log \
	   && grep -q "\\[softsfi\\] tensor=refused" $(BUILD)/qemu-pcid-serial.log \
	   && grep -q "\\[softsfi\\] heap=refused" $(BUILD)/qemu-pcid-serial.log \
	   && grep -q "\\[softsfi\\] unknown=refused" $(BUILD)/qemu-pcid-serial.log \
	   && grep -q "\\[softsfi\\] unknown-base=refused" $(BUILD)/qemu-pcid-serial.log \
	   && grep -q "\\[softsfi\\] two-tenant SFI+SID sandbox sealed" $(BUILD)/qemu-pcid-serial.log \
	   && grep -q "\\[sva\\] mm↔ssid Soft-SMMU SVA sealed" $(BUILD)/qemu-pcid-serial.log \
	   && grep -q "\\[opinject\\] resident worker + hot-add sealed" $(BUILD)/qemu-pcid-serial.log \
	   && grep -q "\\[softnoi\\] two-tenant fake NoI admit/refuse sealed" $(BUILD)/qemu-pcid-serial.log \
	   && grep -q "FABRIC IPC + TENSOR ARENA + ACCEL JOB COMPLETE" $(BUILD)/qemu-pcid-serial.log; then \
		if grep -q "\\[mm\\] pcid ok" $(BUILD)/qemu-pcid-serial.log; then \
			echo "qemu-pcid-ci: tagged TLB + SoftNPU /init ok (qemu exit $$ec)"; \
			exit 0; \
		fi; \
		if grep -q "TCG doesn't support requested feature: CPUID.01H:ECX.pcid" $(BUILD)/qemu-pcid-serial.log \
		   && grep -q "\\[mm\\] pcid fallback" $(BUILD)/qemu-pcid-serial.log; then \
			echo "qemu-pcid-ci: TCG cannot advertise PCID; CPUID gate + fallback ok (qemu exit $$ec)"; \
			exit 0; \
		fi; \
	fi; \
	echo "qemu-pcid-ci: pcid ok/fallback banner missing or bad exit (qemu exit $$ec)"; \
	exit 1

# Forced full-flush fallback (stock qemu64 may already lack PCID).
qemu-nopcid-ci: $(LOADER_ELF)
	mkdir -p $(BUILD)
	rm -f $(BUILD)/qemu-nopcid-serial.log
	set +e; \
	timeout --signal=KILL 45s $(QEMU) $(QEMU_FLAGS) -cpu $(QEMU_CPU),-pcid $(QEMU_CI_APPEND) \
		> $(BUILD)/qemu-nopcid-serial.log 2>&1; \
	ec=$$?; \
	set -e; \
	cat $(BUILD)/qemu-nopcid-serial.log; \
	if { [ $$ec -eq 0 ] || [ $$ec -eq 1 ]; } \
	   && grep -q "\\[mm\\] kpti ok" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -q "\\[mm\\] pcid fallback" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -q "\\[mm\\] cow ok" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[mm] cow private page-table ownership recorded" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[mm] cow template root references recorded" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[mm] cow private frame ownership recorded" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[mm] cow template reference detached after private copy" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[mm] cow ownership refusal preserves mappings and frame count" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -q "\\[init\\] clone ok (shared aspace)" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -q "\\[init\\] wide syscall arguments refused" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -q "\\[init\\] mmap grow ok" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -q "\\[init\\] older arena capability survives allocation" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -q "\\[init\\] tracked unmap refusal preserves pin" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[init] multiple DMA pins independently unmapped" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[init] clone shares DMA pin authority" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[init] blocked IPC delivers once and reports copy faults" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[init] blocked accel consumes once and reports copy faults" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[init] accel backpressure preserves result and retries" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[init] endpoint grant refuses invalid targets and authority" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[init] endpoint revocation refuses invalid authority and flags" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[init] endpoint close invalidates handles" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[init] clone thread exit preserves parent and quarantines tids" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[init] retired thread slots reused with fresh tids; parent alive" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[init] illegal-instruction clone retired; parent alive" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[init] read/write/execute fault clones retired; parent alive" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[mm] initial private page-table ownership recorded" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[mm] boot image reservation ownership recorded" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[mm] mmap ownership recorded before commit" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[fault] retired user illegal-instruction thread" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[init] clone refuses unmapped windows before allocating tids" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[mm] mmap rollback preserves mappings and frame count" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[boot] ELF load preflight ok (native machine, file-backed entry, disjoint loads)" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[mm] private aspace allocation rollback preserves frame count" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[boot] ELF reservation rollback preserves frame count" $(BUILD)/qemu-nopcid-serial.log \
	   && test "$$(grep -cF "[sched] retired shared-root user thread" $(BUILD)/qemu-nopcid-serial.log)" -ge 2 \
	   && grep -qF "[accel] completion cached until wait" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[accel] consumed completion for one blocked waiter" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[ipc] queued message completed one blocked receive" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[probe] bootstrap capabilities refused across roots" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[probe] private cap space IPC ok" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[init] endpoint grant reaches separate root with WRITE only" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[init] revoked blocked receiver and reused target slot" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[probe] endpoint close cancels receive and preserves private IPC" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[ipc] endpoint close returned NoCap to receivers" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[probe] revoked blocked receive returns NoCap" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -qF "[ipc] revoked receive authority returned NoCap" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -q "\\[blast\\] two-tenant blast radius sealed" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -q "\\[sid\\] two-SID Host1x-shaped submit sealed" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -q "\\[chipsync\\] two-chiplet producer/consumer scoped timelines sealed" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -q "\\[softcct\\] two-chiplet producer/consumer elision sealed" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -q "\\[firewall\\] copy-then-validate race sealed" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -q "\\[greenctx\\] two-queue SoftGreenCtx sealed" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -q "\\[softsfi\\] tensor=refused" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -q "\\[softsfi\\] heap=refused" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -q "\\[softsfi\\] unknown=refused" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -q "\\[softsfi\\] unknown-base=refused" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -q "\\[softsfi\\] two-tenant SFI+SID sandbox sealed" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -q "\\[sva\\] mm↔ssid Soft-SMMU SVA sealed" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -q "\\[opinject\\] resident worker + hot-add sealed" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -q "\\[softnoi\\] two-tenant fake NoI admit/refuse sealed" $(BUILD)/qemu-nopcid-serial.log \
	   && grep -q "FABRIC IPC + TENSOR ARENA + ACCEL JOB COMPLETE" $(BUILD)/qemu-nopcid-serial.log; then \
		echo "qemu-nopcid-ci: full-flush fallback + SoftNPU /init ok (qemu exit $$ec)"; \
		exit 0; \
	fi; \
	echo "qemu-nopcid-ci: pcid fallback banner missing or bad exit (qemu exit $$ec)"; \
	exit 1

qemu-debug: $(LOADER_ELF)
	$(QEMU) $(QEMU_FLAGS) -s -S

# SMP smoke: same guest as qemu-ci plus -smp 2. UP qemu-ci is unchanged.
QEMU_SMP_FLAGS := $(QEMU_FLAGS) -smp 2

qemu-smp: $(LOADER_ELF)
	$(QEMU) $(QEMU_SMP_FLAGS); \
	ec=$$?; \
	if [ $$ec -eq 0 ] || [ $$ec -eq 1 ]; then exit 0; else exit $$ec; fi

qemu-smp-ci: $(LOADER_ELF)
	mkdir -p $(BUILD)
	rm -f $(BUILD)/smp-serial.log
	set +e; \
	timeout --signal=KILL 45s $(QEMU) $(QEMU_SMP_FLAGS) $(QEMU_CI_APPEND) \
		> $(BUILD)/smp-serial.log 2>&1; \
	ec=$$?; \
	set -e; \
	cat $(BUILD)/smp-serial.log; \
	if grep -q "\\[smp\\] AP 1 online" $(BUILD)/smp-serial.log \
	   && grep -q "\\[smp\\] SMP smoke ok" $(BUILD)/smp-serial.log \
	   && grep -q "\\[mm\\] mmap: multiboot1" $(BUILD)/smp-serial.log \
	   && grep -q "\\[mm\\] kaslr slide=0x1000000" $(BUILD)/smp-serial.log \
	   && grep -q "\\[mm\\] pie reloc n=" $(BUILD)/smp-serial.log \
	   && grep -q "\\[mm\\] kaslr unused alias unmapped" $(BUILD)/smp-serial.log \
	   && grep -q "\\[mm\\] higher-half ok" $(BUILD)/smp-serial.log \
	   && grep -q "\\[mm\\] identity teardown ok" $(BUILD)/smp-serial.log \
	   && grep -q "\\[mm\\] aspace isolate ok" $(BUILD)/smp-serial.log \
	   && grep -q "\\[mm\\] kpti ok" $(BUILD)/smp-serial.log \
	   && grep -q "\\[mm\\] pcid" $(BUILD)/smp-serial.log \
	   && grep -q "\\[mm\\] cow ok" $(BUILD)/smp-serial.log \
	   && grep -qF "[mm] cow private page-table ownership recorded" $(BUILD)/smp-serial.log \
	   && grep -qF "[mm] cow template root references recorded" $(BUILD)/smp-serial.log \
	   && grep -qF "[mm] cow private frame ownership recorded" $(BUILD)/smp-serial.log \
	   && grep -qF "[mm] cow template reference detached after private copy" $(BUILD)/smp-serial.log \
	   && grep -qF "[mm] cow ownership refusal preserves mappings and frame count" $(BUILD)/smp-serial.log \
	   && grep -q "\\[cdt\\] revoke descendants ok" $(BUILD)/smp-serial.log \
	   && grep -q "\\[blast\\] two-tenant blast radius sealed" $(BUILD)/smp-serial.log \
	   && grep -q "\\[sid\\] two-SID Host1x-shaped submit sealed" $(BUILD)/smp-serial.log \
	   && grep -q "\\[chipsync\\] two-chiplet producer/consumer scoped timelines sealed" $(BUILD)/smp-serial.log \
	   && grep -q "\\[softcct\\] two-chiplet producer/consumer elision sealed" $(BUILD)/smp-serial.log \
	   && grep -q "\\[firewall\\] copy-then-validate race sealed" $(BUILD)/smp-serial.log \
	   && grep -q "\\[greenctx\\] two-queue SoftGreenCtx sealed" $(BUILD)/smp-serial.log \
	   && grep -q "\\[softsfi\\] tensor=refused" $(BUILD)/smp-serial.log \
	   && grep -q "\\[softsfi\\] heap=refused" $(BUILD)/smp-serial.log \
	   && grep -q "\\[softsfi\\] unknown=refused" $(BUILD)/smp-serial.log \
	   && grep -q "\\[softsfi\\] unknown-base=refused" $(BUILD)/smp-serial.log \
	   && grep -q "\\[softsfi\\] two-tenant SFI+SID sandbox sealed" $(BUILD)/smp-serial.log \
	   && grep -q "\\[sva\\] mm↔ssid Soft-SMMU SVA sealed" $(BUILD)/smp-serial.log \
	   && grep -q "\\[opinject\\] resident worker + hot-add sealed" $(BUILD)/smp-serial.log \
	   && grep -q "\\[softnoi\\] two-tenant fake NoI admit/refuse sealed" $(BUILD)/smp-serial.log \
	   && grep -q "\\[sparsify\\] below-threshold DROP" $(BUILD)/smp-serial.log \
	   && grep -q "\\[fence\\] timeline seq#" $(BUILD)/smp-serial.log \
	   && grep -q "\\[accel\\] SoftNPU F32/F16 soft-float" $(BUILD)/smp-serial.log \
	   && grep -q "\\[window\\] TypedWindow" $(BUILD)/smp-serial.log \
	   && grep -q "\\[ramfs\\] seed embedded" $(BUILD)/smp-serial.log \
	   && grep -q "\\[ramfs\\] open /init ok" $(BUILD)/smp-serial.log \
	   && grep -q "\\[init\\] clone ok (shared aspace)" $(BUILD)/smp-serial.log \
	   && grep -q "\\[init\\] user-thread share-aspace" $(BUILD)/smp-serial.log \
	   && grep -q "\\[init\\] wide syscall arguments refused" $(BUILD)/smp-serial.log \
	   && grep -q "\\[init\\] mmap grow ok" $(BUILD)/smp-serial.log \
	   && grep -q "\\[init\\] older arena capability survives allocation" $(BUILD)/smp-serial.log \
	   && grep -q "\\[init\\] tracked unmap refusal preserves pin" $(BUILD)/smp-serial.log \
	   && grep -qF "[init] multiple DMA pins independently unmapped" $(BUILD)/smp-serial.log \
	   && grep -qF "[init] clone shares DMA pin authority" $(BUILD)/smp-serial.log \
	   && grep -qF "[init] blocked IPC delivers once and reports copy faults" $(BUILD)/smp-serial.log \
	   && grep -qF "[init] blocked accel consumes once and reports copy faults" $(BUILD)/smp-serial.log \
	   && grep -qF "[init] accel backpressure preserves result and retries" $(BUILD)/smp-serial.log \
	   && grep -qF "[init] endpoint grant refuses invalid targets and authority" $(BUILD)/smp-serial.log \
	   && grep -qF "[init] endpoint revocation refuses invalid authority and flags" $(BUILD)/smp-serial.log \
	   && grep -qF "[init] endpoint close invalidates handles" $(BUILD)/smp-serial.log \
	   && grep -qF "[init] clone thread exit preserves parent and quarantines tids" $(BUILD)/smp-serial.log \
	   && grep -qF "[init] retired thread slots reused with fresh tids; parent alive" $(BUILD)/smp-serial.log \
	   && grep -qF "[init] illegal-instruction clone retired; parent alive" $(BUILD)/smp-serial.log \
	   && grep -qF "[init] read/write/execute fault clones retired; parent alive" $(BUILD)/smp-serial.log \
	   && grep -qF "[mm] initial private page-table ownership recorded" $(BUILD)/smp-serial.log \
	   && grep -qF "[mm] boot image reservation ownership recorded" $(BUILD)/smp-serial.log \
	   && grep -qF "[mm] mmap ownership recorded before commit" $(BUILD)/smp-serial.log \
	   && grep -qF "[fault] retired user illegal-instruction thread" $(BUILD)/smp-serial.log \
	   && grep -qF "[init] clone refuses unmapped windows before allocating tids" $(BUILD)/smp-serial.log \
	   && grep -qF "[mm] mmap rollback preserves mappings and frame count" $(BUILD)/smp-serial.log \
	   && grep -qF "[boot] ELF load preflight ok (native machine, file-backed entry, disjoint loads)" $(BUILD)/smp-serial.log \
	   && grep -qF "[mm] private aspace allocation rollback preserves frame count" $(BUILD)/smp-serial.log \
	   && grep -qF "[boot] ELF reservation rollback preserves frame count" $(BUILD)/smp-serial.log \
	   && test "$$(grep -cF "[sched] retired shared-root user thread" $(BUILD)/smp-serial.log)" -ge 2 \
	   && grep -qF "[accel] completion cached until wait" $(BUILD)/smp-serial.log \
	   && grep -qF "[accel] consumed completion for one blocked waiter" $(BUILD)/smp-serial.log \
	   && grep -qF "[ipc] queued message completed one blocked receive" $(BUILD)/smp-serial.log \
	   && grep -qF "[probe] bootstrap capabilities refused across roots" $(BUILD)/smp-serial.log \
	   && grep -qF "[probe] private cap space IPC ok" $(BUILD)/smp-serial.log \
	   && grep -qF "[init] endpoint grant reaches separate root with WRITE only" $(BUILD)/smp-serial.log \
	   && grep -qF "[init] revoked blocked receiver and reused target slot" $(BUILD)/smp-serial.log \
	   && grep -qF "[probe] endpoint close cancels receive and preserves private IPC" $(BUILD)/smp-serial.log \
	   && grep -qF "[ipc] endpoint close returned NoCap to receivers" $(BUILD)/smp-serial.log \
	   && grep -qF "[probe] revoked blocked receive returns NoCap" $(BUILD)/smp-serial.log \
	   && grep -qF "[ipc] revoked receive authority returned NoCap" $(BUILD)/smp-serial.log \
	   && grep -q "FABRIC IPC + TENSOR ARENA + ACCEL JOB COMPLETE" $(BUILD)/smp-serial.log; then \
		echo "qemu-smp-ci: SMP + SoftNPU demo ok (qemu exit $$ec)"; \
		exit 0; \
	fi; \
	echo "qemu-smp-ci: SMP/demo banner missing (qemu exit $$ec)"; \
	exit 1

# virtio-blk: AETHFS01 raw image with /init + /probe. Legacy PCI I/O
# (disable-legacy=off). SoftNPU stays the in-kernel BAR — no extra MMIO.
BOOTFS_IMG := $(BUILD)/bootfs.img
QEMU_BLK_FLAGS := -drive file=$(BOOTFS_IMG),if=none,format=raw,id=bootfs \
	-device virtio-blk-pci,drive=bootfs,disable-legacy=off

$(BOOTFS_IMG): $(INIT_BLOB) $(PROBE_BLOB) scripts/mkbootfs.py
	mkdir -p $(BUILD)
	python3 scripts/mkbootfs.py --out $@ /init=$(INIT_BLOB) /probe=$(PROBE_BLOB)

qemu-blk: $(LOADER_ELF) $(BOOTFS_IMG)
	$(QEMU) $(QEMU_FLAGS) $(QEMU_BLK_FLAGS); \
	ec=$$?; \
	if [ $$ec -eq 0 ] || [ $$ec -eq 1 ]; then exit 0; else exit $$ec; fi

qemu-blk-ci: $(LOADER_ELF) $(BOOTFS_IMG)
	mkdir -p $(BUILD)
	rm -f $(BUILD)/qemu-blk-serial.log
	set +e; \
	timeout --signal=KILL 45s $(QEMU) $(QEMU_FLAGS) $(QEMU_CI_APPEND) $(QEMU_BLK_FLAGS) \
		> $(BUILD)/qemu-blk-serial.log 2>&1; \
	ec=$$?; \
	set -e; \
	cat $(BUILD)/qemu-blk-serial.log; \
	if { [ $$ec -eq 0 ] || [ $$ec -eq 1 ]; } \
	   && grep -q "\\[mm\\] identity teardown ok" $(BUILD)/qemu-blk-serial.log \
	   && grep -q "\\[blk\\] virtio-blk seed /init" $(BUILD)/qemu-blk-serial.log \
	   && grep -q "\\[blk\\] virtio-blk seed /probe" $(BUILD)/qemu-blk-serial.log \
	   && grep -q "\\[ramfs\\] open /init ok" $(BUILD)/qemu-blk-serial.log \
	   && grep -q "\\[mm\\] kpti ok" $(BUILD)/qemu-blk-serial.log \
	   && grep -q "\\[mm\\] cow ok" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[mm] cow private page-table ownership recorded" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[mm] cow template root references recorded" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[mm] cow private frame ownership recorded" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[mm] cow template reference detached after private copy" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[mm] cow ownership refusal preserves mappings and frame count" $(BUILD)/qemu-blk-serial.log \
	   && grep -q "\\[init\\] clone ok (shared aspace)" $(BUILD)/qemu-blk-serial.log \
	   && grep -q "\\[init\\] wide syscall arguments refused" $(BUILD)/qemu-blk-serial.log \
	   && grep -q "\\[init\\] mmap grow ok" $(BUILD)/qemu-blk-serial.log \
	   && grep -q "\\[init\\] older arena capability survives allocation" $(BUILD)/qemu-blk-serial.log \
	   && grep -q "\\[init\\] tracked unmap refusal preserves pin" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[init] multiple DMA pins independently unmapped" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[init] clone shares DMA pin authority" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[init] blocked IPC delivers once and reports copy faults" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[init] blocked accel consumes once and reports copy faults" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[init] accel backpressure preserves result and retries" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[init] endpoint grant refuses invalid targets and authority" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[init] endpoint revocation refuses invalid authority and flags" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[init] endpoint close invalidates handles" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[init] clone thread exit preserves parent and quarantines tids" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[init] retired thread slots reused with fresh tids; parent alive" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[init] illegal-instruction clone retired; parent alive" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[init] read/write/execute fault clones retired; parent alive" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[mm] initial private page-table ownership recorded" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[mm] boot image reservation ownership recorded" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[mm] mmap ownership recorded before commit" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[fault] retired user illegal-instruction thread" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[init] clone refuses unmapped windows before allocating tids" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[mm] mmap rollback preserves mappings and frame count" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[boot] ELF load preflight ok (native machine, file-backed entry, disjoint loads)" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[mm] private aspace allocation rollback preserves frame count" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[boot] ELF reservation rollback preserves frame count" $(BUILD)/qemu-blk-serial.log \
	   && test "$$(grep -cF "[sched] retired shared-root user thread" $(BUILD)/qemu-blk-serial.log)" -ge 2 \
	   && grep -qF "[accel] completion cached until wait" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[accel] consumed completion for one blocked waiter" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[ipc] queued message completed one blocked receive" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[probe] bootstrap capabilities refused across roots" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[probe] private cap space IPC ok" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[init] endpoint grant reaches separate root with WRITE only" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[init] revoked blocked receiver and reused target slot" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[probe] endpoint close cancels receive and preserves private IPC" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[ipc] endpoint close returned NoCap to receivers" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[probe] revoked blocked receive returns NoCap" $(BUILD)/qemu-blk-serial.log \
	   && grep -qF "[ipc] revoked receive authority returned NoCap" $(BUILD)/qemu-blk-serial.log \
	   && grep -q "\\[blast\\] two-tenant blast radius sealed" $(BUILD)/qemu-blk-serial.log \
	   && grep -q "\\[sid\\] two-SID Host1x-shaped submit sealed" $(BUILD)/qemu-blk-serial.log \
	   && grep -q "\\[chipsync\\] two-chiplet producer/consumer scoped timelines sealed" $(BUILD)/qemu-blk-serial.log \
	   && grep -q "\\[softcct\\] two-chiplet producer/consumer elision sealed" $(BUILD)/qemu-blk-serial.log \
	   && grep -q "\\[firewall\\] copy-then-validate race sealed" $(BUILD)/qemu-blk-serial.log \
	   && grep -q "\\[greenctx\\] two-queue SoftGreenCtx sealed" $(BUILD)/qemu-blk-serial.log \
	   && grep -q "\\[softsfi\\] tensor=refused" $(BUILD)/qemu-blk-serial.log \
	   && grep -q "\\[softsfi\\] heap=refused" $(BUILD)/qemu-blk-serial.log \
	   && grep -q "\\[softsfi\\] unknown=refused" $(BUILD)/qemu-blk-serial.log \
	   && grep -q "\\[softsfi\\] unknown-base=refused" $(BUILD)/qemu-blk-serial.log \
	   && grep -q "\\[softsfi\\] two-tenant SFI+SID sandbox sealed" $(BUILD)/qemu-blk-serial.log \
	   && grep -q "\\[sva\\] mm↔ssid Soft-SMMU SVA sealed" $(BUILD)/qemu-blk-serial.log \
	   && grep -q "\\[opinject\\] resident worker + hot-add sealed" $(BUILD)/qemu-blk-serial.log \
	   && grep -q "\\[softnoi\\] two-tenant fake NoI admit/refuse sealed" $(BUILD)/qemu-blk-serial.log \
	   && grep -q "\\[accel\\] SoftNPU F32/F16 soft-float" $(BUILD)/qemu-blk-serial.log \
	   && grep -q "FABRIC IPC + TENSOR ARENA + ACCEL JOB COMPLETE" $(BUILD)/qemu-blk-serial.log; then \
		echo "qemu-blk-ci: virtio-blk → ramfs + SoftNPU /init ok (qemu exit $$ec)"; \
		exit 0; \
	fi; \
	echo "qemu-blk-ci: virtio-blk seed/demo banner missing or bad exit (qemu exit $$ec)"; \
	exit 1

user-init-riscv: target-riscv $(RV_INIT_BLOB)

$(RV_INIT_BLOB): $(USER_DIR)/src/main.rs $(USER_DIR)/user-riscv.ld $(USER_DIR)/Cargo.toml
	mkdir -p $(BUILD)
	cd $(USER_DIR) && cargo build --release --target $(RV_TARGET)
	cp $(RV_INIT_ELF) $(RV_INIT_BLOB)
	@echo "init-riscv.elf $$(wc -c < $(RV_INIT_BLOB)) bytes (static non-PIE ELF64)"

kernel-riscv: target-riscv $(RV_INIT_BLOB)
	cd $(KERNEL_DIR) && cargo build --release --target $(RV_TARGET)
	mkdir -p $(BUILD)
	cp -f $(RV_KERNEL) $(RV_ELF)
	@echo "riscv kernel $$(wc -c < $(RV_ELF)) bytes"

$(RV_ELF): kernel-riscv

# sifive_test at 0x100000: write 0x5555 → qemu exit 0.
qemu-riscv: $(RV_ELF)
	$(QEMU_RV) $(QEMU_RV_FLAGS); \
	ec=$$?; \
	if [ $$ec -eq 0 ] || [ $$ec -eq 1 ]; then exit 0; else exit $$ec; fi

qemu-riscv-ci: $(RV_ELF)
	mkdir -p $(BUILD)
	rm -f $(BUILD)/riscv-serial.log
	set +e; \
	timeout --signal=KILL 45s $(QEMU_RV) $(QEMU_RV_FLAGS) \
		> $(BUILD)/riscv-serial.log 2>&1; \
	ec=$$?; \
	set -e; \
	cat $(BUILD)/riscv-serial.log; \
	if grep -q "FABRIC IPC + TENSOR ARENA + ACCEL JOB COMPLETE" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[mm\\] fdt mmap ok" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[cdt\\] revoke descendants ok" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[blast\\] tenant A=1 B=2" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[blast\\] SpectralCut CrossCut refuse" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[blast\\] Soft SMMU wrong SID abort" $(BUILD)/riscv-serial.log \
	   && grep -qF "[boot] init DMA ready (probe + full user-image pin)" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[blast\\] two-tenant blast radius sealed" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[sid\\] SET_SID-at-submit two tenants" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[sid\\] two-SID Host1x-shaped submit sealed" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[chipsync\\] two-chiplet producer/consumer scoped timelines sealed" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[softcct\\] two-chiplet producer/consumer elision sealed" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[firewall\\] copy-then-validate race sealed" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[greenctx\\] two-queue SoftGreenCtx sealed" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[softsfi\\] tensor=refused" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[softsfi\\] heap=refused" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[softsfi\\] unknown=refused" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[softsfi\\] unknown-base=refused" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[softsfi\\] two-tenant SFI+SID sandbox sealed" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[sva\\] mm↔ssid Soft-SMMU SVA sealed" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[opinject\\] resident worker + hot-add sealed" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[softnoi\\] two-tenant fake NoI admit/refuse sealed" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[sparsify\\] below-threshold DROP" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[fence\\] timeline seq#" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[accel\\] SoftNPU F32/F16 soft-float" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[window\\] TypedWindow" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[mm\\] aspace isolate ok" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[ramfs\\] open /init ok" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[init\\] U-mode /init" $(BUILD)/riscv-serial.log \
	   && grep -q "ecall debug_print ok" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[boot\\] PLIC hart0 S-mode" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[plic\\] claim irq=10 SoftNPU used-ring" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[accel\\] used-ring IRQ job#" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[init\\] clone ok (shared aspace)" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[init\\] user-thread share-aspace" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[init\\] wide syscall arguments refused" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[init\\] mmap grow ok" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[init\\] older arena capability survives allocation" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[init\\] tracked unmap refusal preserves pin" $(BUILD)/riscv-serial.log \
	   && grep -qF "[init] multiple DMA pins independently unmapped" $(BUILD)/riscv-serial.log \
	   && grep -qF "[init] clone shares DMA pin authority" $(BUILD)/riscv-serial.log \
	   && grep -qF "[init] blocked IPC delivers once and reports copy faults" $(BUILD)/riscv-serial.log \
	   && grep -qF "[init] blocked accel consumes once and reports copy faults" $(BUILD)/riscv-serial.log \
	   && grep -qF "[init] accel backpressure preserves result and retries" $(BUILD)/riscv-serial.log \
	   && grep -qF "[init] endpoint grant refuses invalid targets and authority" $(BUILD)/riscv-serial.log \
	   && grep -qF "[init] endpoint revocation refuses invalid authority and flags" $(BUILD)/riscv-serial.log \
	   && grep -qF "[init] endpoint close invalidates handles" $(BUILD)/riscv-serial.log \
	   && grep -qF "[init] clone thread exit preserves parent and quarantines tids" $(BUILD)/riscv-serial.log \
	   && grep -qF "[init] retired thread slots reused with fresh tids; parent alive" $(BUILD)/riscv-serial.log \
	   && grep -qF "[init] illegal-instruction clone retired; parent alive" $(BUILD)/riscv-serial.log \
	   && grep -qF "[init] read/write/execute fault clones retired; parent alive" $(BUILD)/riscv-serial.log \
	   && grep -qF "[mm] initial private page-table ownership recorded" $(BUILD)/riscv-serial.log \
	   && grep -qF "[mm] boot image reservation ownership recorded" $(BUILD)/riscv-serial.log \
	   && grep -qF "[mm] mmap ownership recorded before commit" $(BUILD)/riscv-serial.log \
	   && grep -qF "[fault] retired user illegal-instruction thread" $(BUILD)/riscv-serial.log \
	   && grep -qF "[init] clone refuses unmapped windows before allocating tids" $(BUILD)/riscv-serial.log \
	   && grep -qF "[mm] mmap rollback preserves mappings and frame count" $(BUILD)/riscv-serial.log \
	   && grep -qF "[boot] ELF load preflight ok (native machine, file-backed entry, disjoint loads)" $(BUILD)/riscv-serial.log \
	   && grep -qF "[mm] private aspace allocation rollback preserves frame count" $(BUILD)/riscv-serial.log \
	   && grep -qF "[boot] ELF reservation rollback preserves frame count" $(BUILD)/riscv-serial.log \
	   && test "$$(grep -cF "[sched] retired shared-root user thread" $(BUILD)/riscv-serial.log)" -ge 2 \
	   && grep -qF "[accel] completion cached until wait" $(BUILD)/riscv-serial.log \
	   && grep -qF "[accel] consumed completion for one blocked waiter" $(BUILD)/riscv-serial.log \
	   && grep -qF "[ipc] queued message completed one blocked receive" $(BUILD)/riscv-serial.log \
	   && grep -qF "[init] straddle read: <AAAAAAAAAAAAAAAABBBBBBBBBBBBBBBB>" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[init\\] user copy straddle ok (per-page; unmapped tail refused)" $(BUILD)/riscv-serial.log \
	   && grep -q "\\[init\\] attack=map-user-phys refused (phys from arena cap only)" $(BUILD)/riscv-serial.log \
	   && grep -q "U-MODE /init VIA ECALL/SRET" $(BUILD)/riscv-serial.log; then \
		echo "qemu-riscv-ci: U-mode /init + PLIC SoftNPU + clone + demo ok (qemu exit $$ec)"; \
		exit 0; \
	fi; \
	echo "qemu-riscv-ci: userspace/demo banner missing (qemu exit $$ec)"; \
	exit 1

user-init-aarch64: target-aarch64 $(AA_INIT_BLOB)

$(AA_INIT_BLOB): $(USER_DIR)/src/main.rs $(USER_DIR)/user-aarch64.ld $(USER_DIR)/Cargo.toml
	mkdir -p $(BUILD)
	cd $(USER_DIR) && cargo build --release --target $(AA_TARGET)
	cp $(AA_INIT_ELF) $(AA_INIT_BLOB)
	@echo "init-aarch64.elf $$(wc -c < $(AA_INIT_BLOB)) bytes (static non-PIE ELF64)"

kernel-aarch64: target-aarch64 $(AA_INIT_BLOB)
	cd $(KERNEL_DIR) && cargo build --release --target $(AA_TARGET)
	mkdir -p $(BUILD)
	cp -f $(AA_KERNEL) $(AA_ELF)
	@echo "aarch64 kernel $$(wc -c < $(AA_ELF)) bytes"

$(AA_ELF): kernel-aarch64

# Angel SYS_EXIT 0 via -semihosting; CI greps EL0 /init + isolate.
qemu-aarch64: $(AA_ELF)
	$(QEMU_AA) $(QEMU_AA_FLAGS); \
	ec=$$?; \
	if [ $$ec -eq 0 ] || [ $$ec -eq 1 ]; then exit 0; else exit $$ec; fi

qemu-aarch64-ci: $(AA_ELF)
	mkdir -p $(BUILD)
	rm -f $(BUILD)/aarch64-serial.log
	set +e; \
	timeout --signal=KILL 45s $(QEMU_AA) $(QEMU_AA_FLAGS) \
		> $(BUILD)/aarch64-serial.log 2>&1; \
	ec=$$?; \
	set -e; \
	cat $(BUILD)/aarch64-serial.log; \
	if grep -q "FABRIC IPC + TENSOR ARENA + ACCEL JOB COMPLETE" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[mm\\] fdt mmap ok" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[cdt\\] revoke descendants ok" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[blast\\] tenant A=1 B=2" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[blast\\] SpectralCut CrossCut refuse" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[blast\\] Soft SMMU wrong SID abort" $(BUILD)/aarch64-serial.log \
	   && grep -qF "[boot] init DMA ready (probe + full user-image pin)" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[blast\\] two-tenant blast radius sealed" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[sid\\] SET_SID-at-submit two tenants" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[sid\\] two-SID Host1x-shaped submit sealed" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[chipsync\\] two-chiplet producer/consumer scoped timelines sealed" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[softcct\\] two-chiplet producer/consumer elision sealed" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[firewall\\] copy-then-validate race sealed" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[greenctx\\] two-queue SoftGreenCtx sealed" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[softsfi\\] tensor=refused" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[softsfi\\] heap=refused" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[softsfi\\] unknown=refused" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[softsfi\\] unknown-base=refused" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[softsfi\\] two-tenant SFI+SID sandbox sealed" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[sva\\] mm↔ssid Soft-SMMU SVA sealed" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[opinject\\] resident worker + hot-add sealed" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[softnoi\\] two-tenant fake NoI admit/refuse sealed" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[sparsify\\] below-threshold DROP" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[fence\\] timeline seq#" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[accel\\] SoftNPU F32/F16 soft-float" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[map\\] Soft SMMU pin + Memory-cap refuse" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[window\\] TypedWindow" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[mm\\] aspace isolate ok" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[ramfs\\] open /init ok" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[init\\] EL0 /init" $(BUILD)/aarch64-serial.log \
	   && grep -q "svc debug_print ok" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[init\\] clone ok (shared aspace)" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[init\\] user-thread share-aspace" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[init\\] wide syscall arguments refused" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[init\\] mmap grow ok" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[init\\] older arena capability survives allocation" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[init\\] tracked unmap refusal preserves pin" $(BUILD)/aarch64-serial.log \
	   && grep -qF "[init] multiple DMA pins independently unmapped" $(BUILD)/aarch64-serial.log \
	   && grep -qF "[init] clone shares DMA pin authority" $(BUILD)/aarch64-serial.log \
	   && grep -qF "[init] blocked IPC delivers once and reports copy faults" $(BUILD)/aarch64-serial.log \
	   && grep -qF "[init] blocked accel consumes once and reports copy faults" $(BUILD)/aarch64-serial.log \
	   && grep -qF "[init] accel backpressure preserves result and retries" $(BUILD)/aarch64-serial.log \
	   && grep -qF "[init] endpoint grant refuses invalid targets and authority" $(BUILD)/aarch64-serial.log \
	   && grep -qF "[init] endpoint revocation refuses invalid authority and flags" $(BUILD)/aarch64-serial.log \
	   && grep -qF "[init] endpoint close invalidates handles" $(BUILD)/aarch64-serial.log \
	   && grep -qF "[init] clone thread exit preserves parent and quarantines tids" $(BUILD)/aarch64-serial.log \
	   && grep -qF "[init] retired thread slots reused with fresh tids; parent alive" $(BUILD)/aarch64-serial.log \
	   && grep -qF "[init] illegal-instruction clone retired; parent alive" $(BUILD)/aarch64-serial.log \
	   && grep -qF "[init] read/write/execute fault clones retired; parent alive" $(BUILD)/aarch64-serial.log \
	   && grep -qF "[mm] initial private page-table ownership recorded" $(BUILD)/aarch64-serial.log \
	   && grep -qF "[mm] boot image reservation ownership recorded" $(BUILD)/aarch64-serial.log \
	   && grep -qF "[mm] mmap ownership recorded before commit" $(BUILD)/aarch64-serial.log \
	   && grep -qF "[fault] retired user illegal-instruction thread" $(BUILD)/aarch64-serial.log \
	   && grep -qF "[init] clone refuses unmapped windows before allocating tids" $(BUILD)/aarch64-serial.log \
	   && grep -qF "[mm] mmap rollback preserves mappings and frame count" $(BUILD)/aarch64-serial.log \
	   && grep -qF "[boot] ELF load preflight ok (native machine, file-backed entry, disjoint loads)" $(BUILD)/aarch64-serial.log \
	   && grep -qF "[mm] private aspace allocation rollback preserves frame count" $(BUILD)/aarch64-serial.log \
	   && grep -qF "[boot] ELF reservation rollback preserves frame count" $(BUILD)/aarch64-serial.log \
	   && test "$$(grep -cF "[sched] retired shared-root user thread" $(BUILD)/aarch64-serial.log)" -ge 2 \
	   && grep -qF "[accel] completion cached until wait" $(BUILD)/aarch64-serial.log \
	   && grep -qF "[accel] consumed completion for one blocked waiter" $(BUILD)/aarch64-serial.log \
	   && grep -qF "[ipc] queued message completed one blocked receive" $(BUILD)/aarch64-serial.log \
	   && grep -qF "[init] AArch64 x16/x17 preserved" $(BUILD)/aarch64-serial.log \
	   && grep -qF "[init] straddle read: <AAAAAAAAAAAAAAAABBBBBBBBBBBBBBBB>" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[init\\] user copy straddle ok (per-page; unmapped tail refused)" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[init\\] attack=map-user-phys refused (phys from arena cap only)" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[boot\\] GIC SoftNPU doorbell = SPI 40" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[gic\\] claim irq=40 SoftNPU used-ring" $(BUILD)/aarch64-serial.log \
	   && grep -q "\\[accel\\] used-ring IRQ job#" $(BUILD)/aarch64-serial.log \
	   && grep -q "EL0 /init VIA SVC/ERET" $(BUILD)/aarch64-serial.log; then \
		echo "qemu-aarch64-ci: EL0 /init + aspace + GIC SoftNPU IRQ + clone + demo ok (qemu exit $$ec)"; \
		exit 0; \
	fi; \
	echo "qemu-aarch64-ci: userspace/demo banner missing (qemu exit $$ec)"; \
	exit 1

clean:
	rm -rf $(BUILD)
	cd $(KERNEL_DIR) && cargo clean
	cd $(USER_DIR) && cargo clean
	cd $(PROBE_DIR) && cargo clean
	cargo clean

# One-command reproduce (host only, no QEMU): host tests, diligence and
# red-team clips, error-coverage matrix. Prints the red-team stdout sha256 and
# variants / named / allowlisted, and fails if they disagree with the
# `verify` line in docs/SCOREBOARD.md. Same script: python3 scripts/verify.py
.PHONY: verify
verify:
	python3 scripts/verify.py

# Leave-behind evidence pack (docs/business/DISCOVERY.md). Runs the red-team,
# noninterference, isolation-matrix and diligence-demo clips on this checkout
# and bundles their stdout with the commit SHA, toolchain versions and
# DISCOVERY's "does not offer" block into one dated, deterministic tarball
# under build/evidence-pack/ (never committed). Only the file name carries the
# date; two runs on one commit give byte-identical archives. Host software
# clips only: no customer validation, no hardware, no throughput numbers.
.PHONY: evidence-pack
evidence-pack:
	python3 scripts/evidence_pack.py

# Machine-readable refusal catalogue: the red-team text clip turned into JSON
# (attack, class, API, error variant, result, exact line). Generated from the
# same clip `make red-team` prints; aether-redteam --json fails if the clip and
# examples/red-team/refusal-catalogue.tsv differ in any attack or position.
# Adds no attack; the text clip and its sha256 are unchanged.
REDTEAM_JSON := $(BUILD)/redteam.json
.PHONY: red-team-json
red-team-json:
	mkdir -p $(BUILD)
	cargo run --locked --release --quiet -p aether-redteam > $(REDTEAM_LOG)
	cargo run --locked --release --quiet -p aether-redteam -- --json < $(REDTEAM_LOG) > $(REDTEAM_JSON)
	@echo "red-team-json: wrote $(REDTEAM_JSON)"

# Two-tenant inference isolation (host). Tenants A and B run a tiny i32 MLP
# on SoftNpu with existing ops (Wave/Relu/MatMul/Add/Max) behind Soft SMMU
# IOVAs; tenant C's named attacks run between layers and must all be refused.
# Runs twice and compares the logs byte for byte. Software model only:
# not hardware isolation, not MIG, no performance claim.
.PHONY: two-tenant-infer
TTI_LOG := $(BUILD)/two-tenant-infer.log

two-tenant-infer:
	mkdir -p $(BUILD)
	rm -f $(TTI_LOG) $(TTI_LOG).2
	cargo run --locked -p aether-redteam --quiet --example two_tenant_infer > $(TTI_LOG)
	cargo run --locked -p aether-redteam --quiet --example two_tenant_infer > $(TTI_LOG).2
	cat $(TTI_LOG)
	cmp $(TTI_LOG) $(TTI_LOG).2
	grep -qxF "[demo] tenants=2 attacker=1 attacks=9 refused=9 outputs_match_cpu=true deterministic=true unperturbed=true" $(TTI_LOG)
	@echo "two-tenant-infer: outputs CPU-exact, every attack refused, log byte-identical"

# Two-world tenant noninterference (host) plus Kani bounded model checking.
# World 0: tenants A and B run the MLP + KV attends with tenant C idle.
# World 1: same, with C issuing seeded pseudo-random syscalls and accelerator
# ops between every honest step. A's and B's results, traces, arena bytes,
# Soft-SMMU translations and arena metadata must be byte-identical for every
# seed. C also churns fabric endpoints (create past quota, tenant-checked
# close, stale-id send/recv); A's and B's endpoint views must not change.
# Seven negative controls re-open known holes and must diverge. The
# Kani harnesses (proofs/, `make kani`) take tens of minutes, so they run
# here only with PROOFS=1. "Bounded model-checked", not formally verified.
# Software model only: not hardware, no timing / cache / power side channels.
.PHONY: noninterference kani
NONINTERFERENCE_LOG := $(BUILD)/noninterference.log
NI_SEEDS ?= 512
NI_OPS_PER_GAP ?= 16

noninterference:
	mkdir -p $(BUILD)
	rm -f $(NONINTERFERENCE_LOG)
	cargo run --locked --release -p aether-redteam --quiet --example noninterference -- $(NI_SEEDS) $(NI_OPS_PER_GAP) > $(NONINTERFERENCE_LOG)
	cat $(NONINTERFERENCE_LOG)
	grep -Eq "^\[noninterference\] worlds=2 seeds=$(NI_SEEDS) ops=[0-9]+ divergences=0$$" $(NONINTERFERENCE_LOG)
	test "$$(grep -c "^\[noninterference\] control=.* caught=true$$" $(NONINTERFERENCE_LOG))" = 7
	@if [ "$(PROOFS)" = "1" ]; then bash scripts/run_kani.sh; else echo "[proof] kani=skipped (PROOFS=1 or make kani runs the bounded model-checked harnesses)"; fi
	@echo "noninterference: 0 divergences across seeds; every negative control caught"

kani:
	bash scripts/run_kani.sh

# Pre-silicon tenant-isolation conformance kit (use case B). A backend
# implements the IsolationBackend trait; the kit runs the existing named attack
# classes and prints a per-backend matrix (refused / ACCEPTED / n/a) plus a
# one-line summary. Host-only; not certification, not a partner result, no
# hardware or performance claims. The crate is its own workspace (own
# Cargo.lock), so it needs no entry in the root Cargo.toml; run it by manifest
# path. Not wired into collect_evidence.py / ci.yml here (Codex owns those);
# see the DILIGENCE subsection for how the summary line would feed a report.
ISOLATION_KIT := examples/isolation-kit/Cargo.toml
ISOLATION_MATRIX_LOG := $(BUILD)/isolation-matrix.log
# `make isolation-matrix BACKEND=template` adds the bring-your-own-backend
# template (examples/isolation-kit/template): 15 rows of n/a, accepted=0
# refused=0. Steps: docs/business/ISOLATION_KIT.md. Integrates no runtime.
# `make isolation-matrix BACKEND=aether-soft` prints the same three rows side
# by side (aether-soft, weak sample, template).
BACKEND ?=

isolation-matrix:
	mkdir -p $(BUILD)
	rm -f $(ISOLATION_MATRIX_LOG)
	cargo run --manifest-path $(ISOLATION_KIT) --release --quiet -- $(BACKEND) > $(ISOLATION_MATRIX_LOG) 2>&1
	cat $(ISOLATION_MATRIX_LOG)
	if [ "$(BACKEND)" = "template" ] || [ "$(BACKEND)" = "aether-soft" ]; then \
		grep -qxF "[isolation-kit] backend=template-unimplemented classes=15 applicable=0 refused=0 accepted=0 n/a=15 result=NONCONFORMANT" $(ISOLATION_MATRIX_LOG) && \
		grep -Eq "^\[isolation-kit\] backend=weak-sample-example-only .* accepted=10 .*" $(ISOLATION_MATRIX_LOG); \
	fi
	grep -Eq "^\[isolation-kit\] backend=aether-soft .* accepted=0 .* result=conformant$$" $(ISOLATION_MATRIX_LOG)
	grep -Eq "^\[isolation-kit\] backend=weak-sample-example-only .* result=NONCONFORMANT$$" $(ISOLATION_MATRIX_LOG)
	@echo "isolation-matrix: reference conformant; weak sample shows accepts (kit can fail)"

# Bounded all-or-nothing DMA admission; host software CP execution.
.PHONY: atomic-pipeline
atomic-pipeline:
	cargo run --locked --quiet -p aether-drivers --example atomic_pipeline
