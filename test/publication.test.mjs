import assert from 'node:assert/strict';
import { access, readFile, readdir } from 'node:fs/promises';
import test from 'node:test';
import { DISPLAY_VERSION, SEMVER_VERSION } from '../packages/shared/src/constants.mts';

const read = (relative) => readFile(new URL(`../${relative}`, import.meta.url), 'utf8');

test('release versions stay consistent across package and Windows metadata', async () => {
  const [manifestText, lockText, versionText, installer] = await Promise.all([
    read('package.json'),
    read('package-lock.json'),
    read('VERSION'),
    read('installer/EaWLocalisationHub.iss'),
  ]);
  const manifest = JSON.parse(manifestText);
  const lock = JSON.parse(lockText);
  const displayMatch = /^(\d+\.\d+\.\d+)-beta\.(\d+)(?:-rs)?$/u.exec(DISPLAY_VERSION);
  assert.ok(displayMatch);
  assert.equal(DISPLAY_VERSION, SEMVER_VERSION);
  assert.equal(manifest.version, SEMVER_VERSION);
  assert.equal(lock.version, SEMVER_VERSION);
  assert.equal(lock.packages[''].version, SEMVER_VERSION);
  assert.equal(manifest.eawHub.displayVersion, DISPLAY_VERSION);
  assert.equal(manifest.eawHub.windowsFileVersion, `${displayMatch[1]}.${displayMatch[2]}`);
  assert.equal(versionText.trim(), DISPLAY_VERSION);
  assert.ok(installer.includes(`#define AppVersion "${DISPLAY_VERSION}"`));
  assert.ok(installer.includes(`#define WindowsFileVersion "${manifest.eawHub.windowsFileVersion}"`));
});

test('public repository metadata declares GPL-2.0-only and publication safeguards', async () => {
  const [manifest, ignore, dockerIgnore, license, workflow, audit] = await Promise.all([
    read('package.json'),
    read('.gitignore'),
    read('.dockerignore'),
    read('LICENSE'),
    read('.github/workflows/ci.yml'),
    read('scripts/check-publication.mjs'),
  ]);
  assert.equal(JSON.parse(manifest).license, 'GPL-2.0-only');
  for (const pattern of ['output/', '.playwright-cli/', 'deploy/.env', 'deploy/backups/'])
    assert.match(ignore, new RegExp(pattern.replace('.', '\\.')));
  assert.match(dockerIgnore, /deploy\/\.env/);
  assert.match(license, /GNU GENERAL PUBLIC LICENSE\s+Version 2/);
  assert.doesNotMatch(workflow, /submodules: recursive/);
  // GitHub rejects the whole workflow (zero jobs, reported only as a failed run)
  // when a step mapping such as `with:` is left without indented children.
  const workflowLines = workflow.split(/\r?\n/u);
  workflowLines.forEach((line, index) => {
    const parent = /^(\s*)(?:- )?(?:with|env|steps|jobs|on|permissions):\s*$/u.exec(line);
    if (!parent) return;
    const next = workflowLines.slice(index + 1).find((candidate) => candidate.trim());
    assert.ok(next && /^\s*/u.exec(next)[0].length > parent[1].length, `empty mapping at ci.yml:${index + 1}`);
  });
  assert.match(workflow, /rustup toolchain install stable-x86_64-pc-windows-msvc/);
  assert.match(workflow, /npm ci --prefix rust\/crates\/yrs-compat/);
  assert.match(workflow, /cargo fmt --check/);
  assert.match(workflow, /cargo clippy --locked --all-targets -- -D warnings/);
  assert.match(workflow, /cargo test --locked/);
  assert.match(workflow, /cargo build --release --locked --package eaw-cli --package eaw-agent --package eaw-deployer/);
  assert.doesNotMatch(workflow, /zig/i);
  await assert.rejects(access(new URL('../scripts/bootstrap-zig.ps1', import.meta.url)), { code: 'ENOENT' });
  await assert.rejects(access(new URL('../apps/review-host/src/main.cpp', import.meta.url)), { code: 'ENOENT' });
  assert.match(workflow, /npm run check:publication/);
  assert.match(audit, /Public infrastructure IP detected/);

  const scriptDirectory = new URL('../scripts/', import.meta.url);
  const scriptNames = (await readdir(scriptDirectory)).filter((name) => name.endsWith('.ps1'));
  const powershellSources = await Promise.all(
    scriptNames.map((name) => readFile(new URL(name, scriptDirectory), 'utf8')),
  );
  assert.doesNotMatch(powershellSources.join('\n'), /\bGet-FileHash\b/u);
  assert.match(powershellSources.join('\n'), /Get-EawFileSha256/u);
});

test('Windows and source packages carry the Rust client and deployer artifacts', async () => {
  const [host, client, deployer, source, check, deployerCheck] = await Promise.all([
    read('scripts/build-review-host.ps1'),
    read('scripts/build-client-package.ps1'),
    read('scripts/build-deployer-package.ps1'),
    read('scripts/build-source-package.ps1'),
    read('scripts/verify-client-package.ps1'),
    read('scripts/verify-deployer-package.ps1'),
  ]);
  assert.match(host, /cargo build --release --locked[\s\S]+--package eaw-review/u);
  assert.match(host, /Copy-Item.+eaw-review\.exe/u);
  assert.match(client, /cargo build --release --locked[\s\S]+--package eaw-cli --package eaw-agent/u);
  assert.match(client, /Copy-Item.+agentExecutable/u);
  assert.match(client, /Copy-Item.+cliExecutable/u);
  assert.doesNotMatch(client, /node\.exe|node_modules/u);
  assert.match(deployer, /cargo build --release --locked[\s\S]+--package eaw-deployer/u);
  assert.match(deployer, /Copy-Item.+deployerExecutable/u);
  assert.doesNotMatch(deployer, /node\.exe|node_modules/u);
  assert.match(check, /'eaw-agent\.exe', 'eaw-hub\.exe', 'review\/EaWReview\.exe'/u);
  assert.match(check, /'node\.exe'/u);
  assert.match(deployerCheck, /'eaw-deployer\.exe'/u);
  assert.match(deployerCheck, /'node\.exe'/u);
  assert.match(source, /\$sourceDirectories = .+'rust'/u);
  assert.match(source, /\$excludedDirectoryNames = .+'target'/u);
});
