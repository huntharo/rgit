# Release Signing & Multi-Platform Distribution

This document explains how signed builds and package-manager artifacts are
produced, verified, and distributed across macOS, Linux (Debian/Ubuntu,
Fedora/RHEL, Arch/Omarchy), Homebrew, and Windows/WinGet.

All release package names, identifiers, signing identities, and pinned tool
checksums live in one file:
[`packaging/release-config.json`](../packaging/release-config.json).

---

## 1. One-Time Setup: Apple Signing & Notarization Secrets

macOS signing and notarization run exclusively inside the protected GitHub
Actions `apple-signing` environment (never inside build jobs).

First, create the `apple-signing` environment in **GitHub Settings →
Environments** with protection rules enabled (for example, required reviewers
and/or a deployment branch/tag policy restricting deployments to release tags
and trusted branches). The upload script verifies that the environment exists
and is protected before writing any secret.

Then upload all five secrets from 1Password (`PwrDrvr LLC` vault,
`Apple Signing - PwrDrvr` item) to GitHub:

```bash
# 1. List configured 1Password accounts and pick the USER ID for the PwrDrvr vault:
scripts/release/upload-csc-link-from-1password.sh --list-accounts

# 2. Verify protections on `apple-signing` and upload all 5 secrets:
OP_ACCOUNT=<USER_ID> scripts/release/upload-csc-link-from-1password.sh
```

Uploaded secrets on `apple-signing`:

- `CSC_LINK` — base64-encoded `PwrDrvr_DevID_Application.p12`
- `CSC_KEY_PASSWORD` — `.p12` export password
- `APPLE_API_KEY_BASE64` — base64-encoded App Store Connect `AuthKey_*.p8`
- `APPLE_API_KEY_ID` — App Store Connect API key ID
- `APPLE_API_ISSUER` — App Store Connect API issuer UUID

Overrides (`GITHUB_REPOSITORY`, `GITHUB_ENVIRONMENT`, `OP_VAULT_NAME`,
`OP_ITEM_TITLE`, `OP_P12_ATTACHMENT_NAME`, `OP_P8_ATTACHMENT_NAME`) are supported
as environment variables.

### Verifying macOS signing before tagging

- **Pull request dry run:** apply the `ci:release-signing` label to a same-repo PR
  that touches release/packaging files.
- **Manual run:** trigger `.github/workflows/release.yml` via `workflow_dispatch`
  with `sign_macos: true`.

Both paths sign with `Developer ID Application: PwrDrvr LLC (T44CNHC4UH)`
(`--options runtime --timestamp`), verify `codesign --verify --all-architectures --strict`,
submit to Apple's notarization service (`xcrun notarytool submit --wait`), and
fail closed unless Apple returns `status: Accepted`.

---

## 2. Cutting a Release

1. Update `[workspace.package].version` in `Cargo.toml` (and `Cargo.lock`), commit,
   and merge to `main`.
2. Tag and push:
   ```bash
   git tag v0.1.0
   git push origin v0.1.0
   ```
3. `.github/workflows/release.yml` builds, verifies, signs, attests (Sigstore
   provenance via `actions/attest`), and publishes:
   - **macOS (`aarch64`, `x86_64`):** signed & notarized `.tar.gz`
   - **Linux (`x86_64`, `aarch64`, glibc 2.35 baseline on Ubuntu 22.04):**
     - `.tar.gz` (portable, deterministic root-owned)
     - `.deb` (verified in `debian:bookworm-slim`)
     - `.rpm` (verified in `fedora:41`)
     - `.pkg.tar.zst` (Arch / Omarchy `pacman -U`, verified in `archlinux:base` + `.PKGINFO`/root-owner check)
   - **Windows (`x86_64`):** portable `.zip` with `<bin>.exe` at the archive root (WinGet portable layout)
   - **Verification & compliance:** `rgit-verification-v3.tar.gz` (Anneal Receipt Schema v3), `rgit-sbom.json`, `LICENSES.tsv`, `Cargo.lock`, `SHA256SUMS.txt`
   - **Package-manager manifests bundle:** `<pkg>-<version>-package-manifests.tar.gz` containing ready-to-submit definitions for Omarchy, AUR, Homebrew, and WinGet.

---

## 3. Linux Distribution: Omarchy & AUR

Every release emits two Arch-family recipes inside `<pkg>-<version>-package-manifests.tar.gz`:

### Omarchy (`omacom/omarchy-pkgs` → `pkgs.omarchy.org`)

Omarchy builds its own signed `pacman` packages (`x86_64` and `aarch64`) across
`edge` → `rc` → `stable` from PRs to `omacom/omarchy-pkgs`:

1. Extract `package-manifests/omarchy/pkgbuilds/<pkg>/` from the release bundle
   (`PKGBUILD` + `.omarchy/package.json`).
2. Fork `omacom/omarchy-pkgs`, copy `pkgbuilds/<pkg>/` into the fork, and test:
   ```bash
   bin/build --package <pkg>
   python helpers/upstream-watch.py check pkgbuilds/<pkg>
   ```
3. Open a PR to `omacom/omarchy-pkgs`. Because `.omarchy/package.json` includes an
   upstream GitHub Release watcher (`v(?P<version>[0-9]+(?:\.[0-9]+)*)`), future
   GitHub Releases are picked up automatically without new PRs.

### Arch User Repository (`<pkg>-bin`)

Omarchy users can also install immediately via `omarchy pkg add <pkg>-bin` (or
`Install > AUR`) before `omacom/omarchy-pkgs` merges:

1. Extract `package-manifests/aur/<pkg>-bin/` (`PKGBUILD` + `.SRCINFO`).
2. Push to `ssh://aur@aur.archlinux.org/<pkg>-bin.git`.

---

## 4. Homebrew (`pwrdrvr/homebrew-tap`)

Extract `package-manifests/homebrew/Formula/<pkg>.rb` from the release bundle
into `Formula/<pkg>.rb` in `pwrdrvr/homebrew-tap`. It supports macOS (`arm64`
and Intel) and Linux (`arm64` and `x86_64`).

---

## 5. Windows Trusted Signing & WinGet

Windows Authenticode signing is wired in a separate manual / PR-labeled workflow
(`.github/workflows/windows-signing.yml`) until the Azure Trusted Signing
environment is configured.

### Setup (`windows-signing` GitHub Environment)

Create the `windows-signing` environment on the repository with:

- **Variables:**
  - `WIN_AZURE_SIGN_PUBLISHER_NAME` = `PwrDrvr LLC`
  - `WIN_AZURE_SIGN_ENDPOINT` = your Azure Trusted Signing endpoint URL
  - `WIN_AZURE_SIGN_ACCOUNT` = your Code Signing Account name
  - `WIN_AZURE_SIGN_PROFILE` = your Certificate Profile name
- **Secrets:**
  - `AZURE_TENANT_ID`
  - `AZURE_CLIENT_ID`
  - `AZURE_CLIENT_SECRET`

### Testing & Enabling

1. Trigger `.github/workflows/windows-signing.yml` via `workflow_dispatch` (or
   apply the `ci:windows-signing` label to a same-repo PR).
2. `windows-prepare` builds the release binary and prepares pinned Microsoft
   `TrustedSigning 0.5.8` (catalog-verified, checksum-sealed) with zero secrets.
3. `windows-sign` verifies the out-of-band SHA-256 digest, signs with
   `PwrDrvr LLC` + RFC 3161 timestamp, packages the portable `.zip`, generates
   WinGet `1.10.0` portable manifests, and runs `scripts/release/verify-winget-manifest.ps1`
   (`winget validate`, loopback `winget install`, `--version`, Authenticode check,
   and `winget uninstall`).
4. Once green, promote `windows-prepare` → `windows-sign` into `release.yml` and
   submit the generated `winget/manifests/...` folder from the release bundle to
   `microsoft/winget-pkgs`.

---

## 6. Renaming Before Public Package-Manager Submission

Before submitting to public registries (crates.io, AUR, `omacom/omarchy-pkgs`,
Homebrew, or `microsoft/winget-pkgs`), if you rename the project:

1. Update `packaging/release-config.json` (`package_name`, `binary_name`,
   `display_name`, `repository`, `homepage`, `windows.winget_*`,
   `homebrew.formula_class`).
2. Update the binary/package name in `Cargo.toml` / `crates/rgit-cli/Cargo.toml`.
3. Re-run `python3 scripts/release/check-release-contract.py` and
   `python3 -m unittest discover -s scripts/release -p 'test_*.py' -v`.
