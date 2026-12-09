# openRMS-Beacon

**Provides:** `openrms-beacon`, a small sysop-side agent that tells openRMS Atlas what an RMS
gateway is doing right now: the radio's current frequency (read from Hamlib `rigctld`, read-only),
the modem in use, busy state, and which modems are really running. No SDR needed.
**Consumes:** openRMS Atlas API (heartbeat, `/me/gateways`), an Accounts-minted `ormk_` key, and
optionally `rigctld`. **Status:** planned (v0.1 in progress). **License:** MIT.

Runs on Linux, Windows and macOS (x86_64, aarch64, and best-effort armv7/armv6/riscv64).
Design and milestones: see `docs/PLAN.md`.
