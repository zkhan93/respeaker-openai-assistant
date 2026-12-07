# Releasing

How a signed, notarised `Raneen.dmg` and the Linux `.deb`s get built, and what
they need from you.

- **The pipeline** → [`.github/workflows/release.yml`](../.github/workflows/release.yml)
- **The gates it runs first** → [`.github/workflows/tests.yml`](../.github/workflows/tests.yml)

---

## Cutting a release

```bash
git tag v0.2.0
git push origin v0.2.0
```

That is the whole procedure. The tag is the version: the workflow stamps
`CFBundleShortVersionString` from it, so the bundle can never disagree with the
release it is attached to.

To prove the signing and notarisation path **without** minting a version, run the
workflow manually from the Actions tab. It builds, signs, notarises and uploads an
artefact, and publishes nothing.

---

## What it does, in order

| | |
| --- | --- |
| 1 | Rust unit tests, Swift unit tests, and the conformance suite in **strict** mode |
| 2 | Stamps the version from the tag and the build number from the run number |
| 3 | Imports the Developer ID certificate into a temporary keychain |
| 4 | `make dmg` — builds the core, assembles the bundle, signs it, packages it |
| 5 | Verifies the signature, then notarises with Apple and staples the ticket |
| 6 | Asks Gatekeeper what it thinks, on the mounted image |
| 7 | Uploads the DMG as a workflow artefact (publishing comes later, below) |
| 8 | Deletes the keychain, even if an earlier step failed |

Then, in parallel, the Linux jobs build the `.deb`s ("Linux", below). Finally
the **`publish`** job (tags only) runs once *every* platform has succeeded. It
checks that each platform's asset is present and creates the GitHub release with
all of them in one step.

**A release carries every platform or it does not exist.** No build job
publishes on its own. Until 2026-12-05 the macOS job created the release
itself, which was fine with one platform; with two, a Linux failure would have
left a Mac-only release, and a Linux user would see a version with nothing to
install. If any platform fails, nothing is published. Fix it and push the tag
again: delete the tag (`git push --delete origin v0.6.0`), fix the problem, and
re-tag. Adding a platform means adding its file name to the check in
`publish`, which then refuses to publish without it.

Releases before v0.6.0 have only the DMG, because the Linux app did not exist
yet.

**The gates run again here on purpose.** A tag can be pushed at a commit whose test
run never finished — or was never triggered — and a signed, notarised artefact is
the one thing that must never ship untested.

**Strict mode matters.** Cases in the conformance suite skip when an optional
dependency is missing, which is right on a laptop and wrong on a build server.
Before `RANEEN_SUITE_STRICT`, CI ran 7 of 11 cases and reported success: the two
wake-word cases and the two ZeroMQ cases were skipped for want of a model download
and `pyzmq`, and the summary line said "7 passed" without saying what had not been
tried.

---

## Linux

The same tag also produces `raneen_<version>-1_amd64.deb` and
`raneen_<version>-1_arm64.deb`, attached to the same GitHub release. They need
no secrets. Two jobs in `release.yml`:

- **`linux`** builds each architecture on Ubuntu 24.04 (x86_64 and arm64
  runners), installs the package with `apt` on the runner, and smoke-tests it.
  The build is `apps/raneen-linux/scripts/build-deb.sh`, and you can run the
  same script locally with `make deb`.
- **`publish`** (shared with macOS, above) creates the release only once both
  architectures and the macOS build have succeeded.

What is in the package:

| | |
| --- | --- |
| `/usr/bin/raneen` | the GTK shell |
| `/usr/lib/raneen/raneen-core-x86-64-v{2,3,4}` | the core, one per x86-64 level (amd64) |
| `/usr/lib/raneen/raneen-core` | the core (arm64: one build) |
| `/usr/share/gnome-shell/extensions/raneen-indicator@…` | the floating indicator, for all users; each enables it once |
| `/usr/share/applications`, `icons`, `metainfo` | launcher, icons, the GNOME Software listing |

**Why three x86 cores.** whisper.cpp fixes its instruction set at compile
time. The shell reads `/proc/cpuinfo` at launch and spawns the highest level the
CPU supports. One core built for AVX2 would crash with SIGILL on older CPUs,
and one built for SSE4.2 would run newer CPUs at a fraction of their speed.

**Watch out: `GGML_NATIVE=OFF` does not mean "baseline".** In this ggml version,
turning native tuning off turns AVX, AVX2, FMA, F16C and BMI2 *on* by default.
A plain build is therefore an x86-64-v3 binary. The script sets every flag
explicitly for each level, builds each level in its own target directory
(`whisper-rs-sys` does not rebuild when a `GGML_*` variable changes), and then
**disassembles ggml's functions and refuses to package a core with
instructions above its level**. If that check fails in CI, a flag has stopped
reaching CMake; do not loosen the check to make the build pass.

**Built on the oldest supported Ubuntu.** Library dependencies are computed by
`dpkg-shlibdeps` from what the binaries were linked against, so building on a
newer Ubuntu would raise the minimum GTK and glibc versions and the package
would refuse to install on 24.04.

**One version line for every platform: the tag.** `v0.6.0` makes
`Raneen-0.6.0-arm64.dmg` and `raneen_0.6.0-1_amd64.deb`. The `-1` is Debian's
packaging revision, not a second version, the same way `CFBundleVersion` is
the Mac's build counter. Three places carry the tag into the Linux build, and
CI checks the first:

- `raneen --version` and the About dialog (`RANEEN_VERSION` at compile time).
  The smoke test fails if the installed binary reports anything else.
- the package's `Version:` field;
- the release entry in the GNOME Software listing (`metainfo.xml`), rewritten
  at packaging time, so nobody has to edit it per release.

`apps/raneen-linux/Cargo.toml`'s version only shows in local builds without a
tag. It is kept at the latest released tag so those agree with the Mac app.
Untagged CI builds are `0.0.0~dev<run>`: apt sorts `~` below every real
release, so a test build is never offered as an upgrade.

**The Maintainer field** is `Raneen maintainers <maintainers@raneen.invalid>`
unless `DEB_MAINTAINER` is set. It is not taken from git, so nobody's personal
address ends up in a public package by accident.

**Not yet:** an apt repository or PPA (so `apt upgrade` picks up new versions),
a signed repository, and Flatpak. See ROADMAP step 15.

## Secrets

Seven, all under **Settings → Secrets and variables → Actions**.

### Signing

| Secret | What it is |
| --- | --- |
| `MACOS_CERTIFICATE_P12` | base64 of a `.p12` holding the **Developer ID Application** certificate *and* its private key |
| `MACOS_CERTIFICATE_PASSWORD` | the password you set while exporting that `.p12` |
| `MACOS_KEYCHAIN_PASSWORD` | any random string — the password for the throwaway keychain CI creates |
| `MACOS_SIGNING_IDENTITY` | the identity's full name, e.g. `Developer ID Application: ACME LLP (TEAMID1234)` |

To produce the first one: **Keychain Access → login → My Certificates**, find the
Developer ID Application entry, expand it to confirm a private key is attached,
right-click → **Export** → `.p12` with a password. Then:

```bash
base64 -i certificate.p12 | tr -d '\n' | pbcopy
```

The `tr -d '\n'` is not decoration — a single-line value avoids any question about
how the decoder treats wrapped input.

For the identity name:

```bash
security find-identity -v -p codesigning
```

`MACOS_SIGNING_IDENTITY` is not really secret — it is embedded in every binary you
have ever signed — but keeping it here keeps the team ID out of build logs, and it
costs nothing.

For `MACOS_KEYCHAIN_PASSWORD`, anything will do:

```bash
openssl rand -base64 24
```

### Notarisation

| Secret | What it is |
| --- | --- |
| `NOTARY_ISSUER_ID` | App Store Connect API **Issuer ID** (a UUID) |
| `NOTARY_KEY_ID` | the API key's **Key ID** |
| `NOTARY_PRIVATE_KEY` | base64 of the `AuthKey_XXXXXXXXXX.p8` file |

**App Store Connect → Users and Access → Integrations → App Store Connect API**.
Generate a **Team Key** with at least the **Developer** role. The Issuer ID is shown
at the top of that page; the Key ID sits beside the key you just made.

```bash
base64 -i AuthKey_XXXXXXXXXX.p8 | tr -d '\n' | pbcopy
```

**The `.p8` downloads exactly once.** Apple will not let you fetch it again — if it
is lost, revoke the key and make another.

An API key is used rather than an Apple ID and app-specific password because it is
scoped to notarisation, revocable on its own, and unaffected by two-factor prompts
on a human's account. If you would rather use the Apple ID route, swap the three
secrets for `NOTARY_APPLE_ID`, `NOTARY_PASSWORD` (an app-specific password from
appleid.apple.com) and `NOTARY_TEAM_ID`, and change the `notarytool submit`
arguments to:

```bash
--apple-id "$NOTARY_APPLE_ID" --password "$NOTARY_PASSWORD" --team-id "$NOTARY_TEAM_ID"
```

#### When notarisation fails

The step reports Apple's verdict as a job **annotation** as well as in the log,
because annotations are readable without signing in to GitHub and logs are
not. When Apple judged the app and rejected it, a second annotation quotes
Apple's notarisation log, naming the file and the rule it broke.

- **`HTTP status code: 403. A required agreement is missing or has expired.`**
  Not a code or signing problem. The Apple Developer Program membership has
  lapsed, or Apple published an updated program agreement that the account
  holder has not accepted yet. Renew the membership or accept the agreement at
  developer.apple.com/account, then release again. This stopped v0.6.0 on
  2026-12-06, after every test had passed and the app was signed.
- **`status Invalid`**: Apple examined the DMG and refused it. The second
  annotation says why, usually an unsigned nested binary or a missing
  hardened-runtime flag.

---

## Why notarisation is not optional

Signing alone gets a user *"Apple could not verify Raneen is free of malware"* with
no obvious way past it. Notarisation is what turns that into an ordinary open
dialog, and stapling is what lets it work with no network — a first launch on a
plane should not fail.

The workflow proves both rather than assuming them: `stapler validate`, then
`spctl --assess` against the app inside the mounted image, which is the closest a
runner gets to a user's first double-click. Before notarisation, `spctl` reports
`rejected / source=Unnotarized Developer ID`.

---

## Deliberately not signed in `tests.yml`

The `raneen-app` job builds and tests the Swift shell on every push, and needs no
secrets — so it runs on forks and pull requests. Signing lives only in
`release.yml`, where secrets are unavailable to fork PRs by design.

---

## Known gaps

**Wake-word models are not in the bundle.** The core looks beside its own
executable first, then `~/.cache/raneen/wakeword`, and `tools/fetch-wakeword-models.sh`
fills the latter. That is fine for a developer and **wrong for a released app**: the
settings window currently tells a user to run a shell script from a repository they
do not have. Bundling `melspectrogram.onnx`, `embedding_model.onnx` and one
classifier is about 3.2 MB and needs only two `cp` lines in the Makefile — the
blocker is confirming the openWakeWord model licence permits redistribution inside
a signed binary, which is a different question from pip-installing them.

**x86_64 is not built for macOS.** An x86_64 build has to choose an AVX baseline at compile
time and then either crashes with SIGILL on older CPUs or leaves performance on
newer ones. See ROADMAP, "deliberately not doing". *(Linux does ship x86_64,
as one core per x86-64 level; see "Linux" above.)*

The arm64 build is portable across every Apple Silicon Mac **only because
`.cargo/config.toml` sets `GGML_NATIVE=OFF`.** Without it, ggml tunes to whoever
compiled it and a core built on an M2 or later contains `i8mm` instructions that
`SIGILL` on an M1 — the same class of bug as the x86 one, on ARM, and invisible
to whoever built it. Do not remove that setting to chase a benchmark, and do not
"fix" a macOS build failure in ggml by moving to a newer Xcode: that makes it
compile *by enabling the instructions*, which ships the crash. See
LEARNINGS.md, "aarch64 mandates NEON, but ggml opts into more than NEON".

The release job also asserts `uname -m` is `arm64`, because an Intel runner would
produce an artefact identical in name and version to a correct one.

**The Python conformance run is not in CI.** `./protocol/run-suite.sh python` passes
locally and is the drift protection that keeps two implementations honest, but it
needs its ~12 s startup budgeted. Rust only, for now.
