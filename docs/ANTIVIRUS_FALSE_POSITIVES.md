# Antivirus false positives

Unsigned, locally built Rust binaries and Inno Setup installers regularly trip single-engine
heuristics. This page records the evidence used to distinguish a heuristic false positive from a
real supply-chain incident, and the case history.

## Policy

1. **The signed artifact is the boundary.** A published release is never silently replaced because
   an engine dislikes its bytes. The SHA-256 manifest and detached Ed25519 signatures stay valid.
2. **A detection is investigated, not dismissed.** Record the engines, hashes and evidence; publish
   the result.
3. **A single generic heuristic is not proof of malware.** Equally, it is not proof of safety: the
   evidence chain below has to hold.
4. **Submissions go to the vendor.** False-positive reports are sent to the engine's vendor with the
   hash, signature, source tag and a reproduction description. A rebuild is only considered if a
   vendor confirms a real detection or the evidence chain breaks.

## Case: v3.24.0 portable zip (2026-12-13)

| Item | Value |
| :--- | :--- |
| Flagged file | `Aurelia-v3.24.0-win64.zip` |
| SHA-256 | `3a910530010e4890f2533b9222a44efc04a03ea113b905e5d2ba3d7ea87874cd` |
| Report | https://www.virustotal.com/gui/file/3a910530010e4890f2533b9222a44efc04a03ea113b905e5d2ba3d7ea87874cd |
| Detection | Rising: `Trojan.Kryptik@AI.80 (RDML:Akuul9pcocALx038brZGWQ)` |
| VT ratio | **1 / 73** for the zip, **1 / 69** for the contained `aurelia.exe` |
| Contained exe | `aurelia.exe`, SHA-256 `59a6e55647afe2ea15206f0a00dbce200ed9cb6322173b3cae8f2cec6e8e4fb9` |
| Installer (same release) | `2b05bd8b33b5a0843e584dbf4928aa8a8e6fda5737965e3ba73264fe2fd67580`, 5 / 73: APEX, Cylance, DeepInstinct, Rising, Skyhigh |

### Evidence chain

- **Signature:** the zip, installer and `SHA256SUMS.txt` all verify against
  `keys/aurelia-publisher-2026.pub` (Ed25519). The published GitHub asset digest matches the local
  SHA-256.
- **Build match:** the `aurelia.exe` inside the zip is byte-identical (SHA-256) to the local
  `target/release/aurelia-app.exe` produced by the release build; its PE timestamp is the release
  build time.
- **Contents:** the zip contains only `aurelia.exe`, the icon, and the five documentation files. No
  installer dropper, script, DLL or second executable.
- **Packer:** no UPX marker, no section-name packer signature; normal six-section MSVC PE.
- **Defender:** `MpCmdRun -Scan -ScanType 3` reports no threats for the contained exe.
- **Imports:** `kernel32`, `user32`, `gdi32`, `dwmapi`, `shell32`, `ole32`, `oleaut32`, `advapi32`,
  `d3d11`, `dxgi`, `ntdll`, `bcryptprimitives`, `VCRUNTIME140`. No `WinHttp`/`WinInet`/`WSA`/
  `UrlMon` networking imports. The only registry imports are read-only font-enumeration calls
  (`RegOpenKeyExW`, `RegEnumValueW`, `RegCloseKey`); there are no service, token or run-key writes.
  `CreateProcessW` and `cmd.exe` strings come from Rust's standard library process module, not
  from application code (the source has no `Command::new`).
- **Strings:** the only process-related strings come from Rust's standard library process module
  (`cmd.exe` argument handling, `CreateProcessW`); the URLs found are font/XMP license namespaces
  and an egui documentation link. No remote endpoint, persistence key or download command.
- **Detection character:** the name is an AI cryptor heuristic (`Kryptik@AI`), not a family match
  with behavioural evidence; the installer's extra engines are the same unsigned-Inno heuristics
  recorded for earlier releases.

### Differential against v3.23.0

The same engines already flag the **installer** on every release, so installer heuristics are
chronic rather than new:

| Release | Portable zip | Installer |
| :--- | :--- | :--- |
| v3.23.0 | 0 / 64 malicious | 5 / 65: APEX, Cylance, DeepInstinct, Rising, Skyhigh |
| v3.24.0 | **1 / 73** (Rising only) | 5 / 73: the same five |

The v3.24.0 executable is 8,624,128 bytes versus 8,587,776 for v3.23.0 (+36 KiB). The source diff
between the tags is limited to the APNG exporter, the text-create undo step, documentation,
version strings, tests and the installer version. Import tables are unchanged: no networking,
service or write-registry APIs were added. That makes a new payload implausible; the more likely
explanation is an AI heuristic reacting to the changed binary.

### Conclusion

The evidence supports a **vendor-side heuristic false positive**, not a compromised artifact. The
artifact is the signed release built from tag `v3.24.0`; nothing in the binary, package or source
state indicates a payload, dropper or persistence mechanism, and the only newly flagged file is an
exe whose build matches the release tree.

### Response

- The artifact is left unchanged and the signed release stands.
- A false-positive submission is prepared below for Rising (and optionally the installer vendors).
- If Rising confirms a real detection or the evidence chain breaks, treat it as a supply-chain
  incident: revoke the release, rotate the signing key, audit the build machine, and publish a
  security advisory.

## False-positive submission template

> **Subject:** False positive — Aurelia v3.24.0 portable zip
>
> Your engine reports `Trojan.Kryptik@AI.80` for SHA-256
> `3a910530010e4890f2533b9222a44efc04a03ea113b905e5d2ba3d7ea87874cd`
> (`Aurelia-v3.24.0-win64.zip`) and its `aurelia.exe`
> (`59a6e55647afe2ea15206f0a00dbce200ed9cb6322173b3cae8f2cec6e8e4fb9`).
>
> Aurelia is an open-source (GPL-3.0) native Windows illustration application written in Rust:
> https://github.com/LeTrollologist/Aurelia, tag `v3.24.0`. The archive contains only the
> application exe, its icon and the project documentation.
>
> Evidence: the artifact and its manifest carry detached Ed25519 signatures verified by the
> project public key; the GitHub asset digest matches the published SHA-256; the exe is
> byte-identical to the local release build; Microsoft Defender reports no threats; the PE imports
> no networking or persistence APIs and is not packed. The report is 1/73 and the only detection is
> this AI heuristic.
>
> Please reanalyse the files and, if the verdict is a false positive, remove the detection.

## Verification for users

```powershell
certutil -hashfile Aurelia-v3.24.0-win64.zip SHA256
# must equal 3a910530010e4890f2533b9222a44efc04a03ea113b905e5d2ba3d7ea87874cd
Get-Content SHA256SUMS.txt
# verify each .sig against keys/aurelia-publisher-2026.pub
```

The source build is `cargo build --release -p aurelia-app --locked` from the release tag. A rebuilt
binary is not expected to be byte-identical (MSVC timestamps and PDB paths), so the signed digest
and signature, not a rebuild hash, are the integrity boundary.
