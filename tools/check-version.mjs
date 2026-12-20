// Fails when the working tree's version differs from the given base commit. Pull requests must not change
// the version: the maintainer sets it.
import { readFileSync } from 'node:fs';
import { execFileSync } from 'node:child_process';

const base = process.argv[2];
const files = ['src-tauri/tauri.conf.json', 'package.json', 'src-tauri/Cargo.toml', 'crates/lumen/Cargo.toml', 'crates/lumen-cli/Cargo.toml'];
const version = (file, text) =>
  file.endsWith('.json') ? JSON.parse(text).version : text.match(/^\[package\][^[]*?^version\s*=\s*"([^"]*)"/m)?.[1];

let changed = false;
for (const file of files) {
  const before = version(file, execFileSync('git', ['show', `${base}:${file}`], { encoding: 'utf8' }));
  const after = version(file, readFileSync(file, 'utf8'));
  if (before !== after) {
    console.log(`::error file=${file}::The version changed from ${before} to ${after}. Pull requests must not change the version.`);
    changed = true;
  }
}
if (changed) process.exit(1);
console.log('Version unchanged.');
