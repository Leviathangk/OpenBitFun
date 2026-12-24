# HarmonyOS PC (arm64)

The Desktop Package workflow builds a Stage application for HarmonyOS
`2in1` devices on GitHub-hosted Linux when the target is **all**. To build
only the unsigned HAP, run **HarmonyOS PC package** from Actions. The
`harmonyos-pc-arm64-unsigned` artifact is for signing and inspection.
It cannot be installed directly.

For a local build, install Rust with the `aarch64-unknown-linux-ohos`
target, Huawei Command Line Tools 26.0.1.450, Java 21, Node 22, pnpm
and Bun. Put `ohpm` and `hvigorw` on PATH. Set `DEVECO_SDK_HOME` to the
SDK directory and `OHOS_SDK_NATIVE` to its `default/openharmony/native`
subdirectory. From the repository root run

```sh
pnpm install --frozen-lockfile
bun install --cwd src/apps/extension-host --frozen-lockfile
node scripts/desktop-nsh-package.mjs --target aarch64-unknown-linux-ohos \
  --work-dir "$PWD/target/harmonyos-pc"
```

## Release signing

Configure the GitHub environment `harmonyos-pc-release` with required
reviewers, restrict deployments to the main branch and version tags, and
disable admin bypass. Store the base64-encoded Developer ID certificate,
release profile and PKCS#12 keystore in `HARMONYOS_PC_CERT_BASE64`,
`HARMONYOS_PC_PROFILE_BASE64` and `HARMONYOS_PC_P12_BASE64`. Use
`HARMONYOS_PC_PASSWORD` for the shared store and key password. The key
alias is `openbitfun-desktop` and the bundle ID is `com.openbitfun.desktop`.
Enable the repository variable `HARMONYOS_PC_SIGNING=true` once configured.

For a publishing run, check the resolved commit and workflow before approving
the environment deployment. A separate job signs and verifies the HAP,
packs the installer, then signs and verifies the outer `.app`. The installer
is attached after the regular desktop release succeeds. Other platforms do
not wait for HarmonyOS signing. Artifact recovery and single-platform runs
skip HarmonyOS. The desktop updater feed does not distribute this installer.
