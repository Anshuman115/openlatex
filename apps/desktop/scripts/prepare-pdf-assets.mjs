#!/usr/bin/env node

// Verifies the vendored pdfjs-dist browser build against pdf-assets.json and
// publishes an exact copy to public/pdfjs.
//
//   node scripts/prepare-pdf-assets.mjs           verify, then publish
//   node scripts/prepare-pdf-assets.mjs --check   verify only, never mutate
//
// The vendored bytes are the only input: nothing is downloaded or generated,
// and a file the manifest does not list is always an error.

import { createHash, randomBytes } from 'node:crypto';
import { lstat, mkdir, readdir, readFile, rename, rm, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const APP_DIR = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const MANIFEST_FILE = path.join(APP_DIR, 'pdf-assets.json');
const MARKER_FILE = '.openlatex-pdfjs-assets.json';
const GENERATOR_ID = '@openlatex/desktop/pdfjs-assets';
const MANIFEST_FORMAT = 1;

const SHA256_HEX = /^[0-9a-f]{64}$/;
const SRI_SHA512 = /^sha512-[A-Za-z0-9+/]+={0,2}$/;

const ROOT_FILES = new Set(['LICENSE', 'pdf.mjs', 'pdf.worker.mjs']);
const ROOT_DIRS = new Set(['cmaps', 'iccs', 'standard_fonts', 'wasm']);
const KNOWN_LICENSES = new Set([
  'Apache-2.0',
  'BSD-2-Clause',
  'BSD-3-Clause',
  'CC0-1.0',
  'MIT',
  'OFL-1.1',
]);

// Anything here must never reach the vendored tree, the manifest, or the
// published output, whatever a future pdfjs-dist archive happens to contain.
const FORBIDDEN_PATHS = [
  [/(^|\/)quickjs/i, 'QuickJS scripting engine'],
  [/pdf\.sandbox/i, 'PDF JavaScript sandbox'],
  [/(^|\/)(pdf_viewer|viewer)(\/|$)/i, 'viewer bundle'],
  [/(^|\/)(web|legacy|build|types|image_decoders)(\/|$)/i, 'excluded upstream directory'],
  [/(^|\/)LICENSE_LIBERATION$/, 'legacy Liberation 1.07.4 license text'],
  [/fluent|localization|cached-iterable/i, 'viewer-only dependency'],
  [/napi|cairo|node-canvas|nodecanvas/i, 'Node canvas renderer'],
  [/\.map$/i, 'source map'],
  [/\.min\.mjs$/i, 'minified duplicate'],
  [/\.(cjs|d\.ts|d\.mts)$/i, 'type declaration or CommonJS build'],
  [/^(\.DS_Store|Thumbs\.db)$/i, 'filesystem metadata'],
];

// Legacy pdfjs-dist standard_fonts payload replaced by Liberation 2.1.5.
const FORBIDDEN_CONTENT = new Map([
  ['f8ace1f892b2bd9dc1792ba7f097fa7588f84fed48321480e04de5390828221f', 'Liberation Sans Regular 1.07.4'],
  ['361c61b82d575c5c35fd9157fda8b0194bcfcd0d88ea8521a4fb5dd53d33dddc', 'Liberation Sans Bold 1.07.4'],
  ['832b4406dbef23628800d3aaad21048534ac84d7e3ad955be83b8172ed8ef512', 'Liberation Sans Italic 1.07.4'],
  ['a224075ac17495ad0a3af3bc0a419ac0704a8b3fd1095456201fb9b095fc281d', 'Liberation Sans BoldItalic 1.07.4'],
  ['d2c4d5b3e115a519cb58eb691aa64538397e2611f9ebe801392cf9667997e7dc', 'Liberation Fonts 1.07.4 license text'],
]);

const RUNTIME_KEYS = {
  assetBaseUrl: '/pdfjs/',
  moduleUrl: '/pdfjs/pdf.mjs',
  workerUrl: '/pdfjs/pdf.worker.mjs',
  cMapUrl: '/pdfjs/cmaps/',
  standardFontDataUrl: '/pdfjs/standard_fonts/',
  wasmUrl: '/pdfjs/wasm/',
  iccUrl: '/pdfjs/iccs/',
};

const USAGE = 'usage: prepare-pdf-assets.mjs [--check]';

function fail(message) {
  throw new Error(message);
}

function sha256(buffer) {
  return createHash('sha256').update(buffer).digest('hex');
}

function sortedNames(names) {
  return [...names].sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));
}

function segmentsOf(relativePath, label) {
  if (typeof relativePath !== 'string' || relativePath.length === 0) {
    fail(`${label}: expected a non-empty relative path`);
  }
  if (relativePath.includes('\0')) {
    fail(`${label}: ${JSON.stringify(relativePath)} contains a null byte`);
  }
  if (relativePath.includes('\\')) {
    fail(`${label}: ${JSON.stringify(relativePath)} must use POSIX separators`);
  }
  if (path.posix.isAbsolute(relativePath) || /^[A-Za-z]:/.test(relativePath)) {
    fail(`${label}: ${JSON.stringify(relativePath)} must be relative`);
  }
  const segments = relativePath.split('/');
  for (const segment of segments) {
    if (segment === '' || segment === '.' || segment === '..') {
      fail(`${label}: ${JSON.stringify(relativePath)} contains an empty or traversal segment`);
    }
    if (segment.trim() !== segment || /[\u0000-\u001f\u007f]/.test(segment)) {
      fail(`${label}: ${JSON.stringify(relativePath)} contains an unsafe segment`);
    }
  }
  if (path.posix.normalize(relativePath) !== relativePath) {
    fail(`${label}: ${JSON.stringify(relativePath)} is not normalised`);
  }
  return segments;
}

function resolveInside(root, relativePath, label) {
  const segments = segmentsOf(relativePath, label);
  const target = path.resolve(root, ...segments);
  if (target !== root && !target.startsWith(root + path.sep)) {
    fail(`${label}: ${JSON.stringify(relativePath)} escapes ${root}`);
  }
  return target;
}

function checkForbidden(relativePath, label) {
  for (const [pattern, reason] of FORBIDDEN_PATHS) {
    if (pattern.test(relativePath)) {
      fail(`${label}: ${JSON.stringify(relativePath)} is a forbidden asset (${reason})`);
    }
  }
}

async function readManifest() {
  let text;
  try {
    text = await readFile(MANIFEST_FILE, 'utf8');
  } catch (error) {
    fail(`cannot read ${MANIFEST_FILE}: ${error.message}`);
  }
  try {
    return JSON.parse(text);
  } catch (error) {
    fail(`${MANIFEST_FILE} is not valid JSON: ${error.message}`);
  }
}

function validateManifest(manifest) {
  if (manifest === null || typeof manifest !== 'object' || Array.isArray(manifest)) {
    fail('manifest must be a JSON object');
  }
  if (manifest.format !== MANIFEST_FORMAT) {
    fail(`manifest format ${JSON.stringify(manifest.format)} is not ${MANIFEST_FORMAT}`);
  }

  const pkg = manifest.package;
  if (pkg === null || typeof pkg !== 'object') fail('manifest.package must be an object');
  if (pkg.name !== 'pdfjs-dist') fail(`manifest.package.name ${JSON.stringify(pkg.name)} is not pdfjs-dist`);
  if (typeof pkg.version !== 'string' || pkg.version.length === 0) fail('manifest.package.version is missing');
  if (pkg.license !== 'Apache-2.0') fail('manifest.package.license is not Apache-2.0');
  if (typeof pkg.archiveUrl !== 'string' || !pkg.archiveUrl.startsWith('https://')) {
    fail('manifest.package.archiveUrl must be an https URL');
  }
  if (typeof pkg.integrity !== 'string' || !SRI_SHA512.test(pkg.integrity)) {
    fail('manifest.package.integrity must be a sha512 SRI string');
  }

  segmentsOf(manifest.vendorRoot, 'manifest.vendorRoot');
  segmentsOf(manifest.outputDir, 'manifest.outputDir');

  const liberation = manifest.liberation;
  if (liberation === null || typeof liberation !== 'object') fail('manifest.liberation must be an object');
  if (typeof liberation.version !== 'string' || liberation.version.length === 0) {
    fail('manifest.liberation.version is missing');
  }
  if (liberation.license !== 'OFL-1.1') fail('manifest.liberation.license is not OFL-1.1');
  if (!Array.isArray(liberation.archives) || liberation.archives.length === 0) {
    fail('manifest.liberation.archives must be a non-empty array');
  }
  for (const archive of liberation.archives) {
    if (typeof archive?.url !== 'string' || !archive.url.startsWith('https://')) {
      fail('manifest.liberation.archives[].url must be an https URL');
    }
    if (typeof archive.sha256 !== 'string' || !SHA256_HEX.test(archive.sha256)) {
      fail(`manifest.liberation.archives[].sha256 is invalid for ${JSON.stringify(archive?.name)}`);
    }
    if (!Number.isSafeInteger(archive.bytes) || archive.bytes < 0) {
      fail(`manifest.liberation.archives[].bytes is invalid for ${JSON.stringify(archive?.name)}`);
    }
  }
  const origins = new Set([`pdfjs-dist-${pkg.version}`, `liberation-fonts-${liberation.version}`]);

  for (const [key, expected] of Object.entries(RUNTIME_KEYS)) {
    const value = manifest.runtime?.[key];
    if (value !== expected) {
      fail(`manifest.runtime.${key} must be ${JSON.stringify(expected)}`);
    }
  }
  if (typeof manifest.standardFonts?.useSystemFonts !== 'boolean') {
    fail('manifest.standardFonts.useSystemFonts must be a boolean');
  }

  if (!Array.isArray(manifest.files) || manifest.files.length === 0) {
    fail('manifest.files must be a non-empty array');
  }
  const seen = new Set();
  let lastPath = '';
  for (const entry of manifest.files) {
    if (entry === null || typeof entry !== 'object') fail('manifest.files entries must be objects');
    segmentsOf(entry.path, 'manifest.files[].path');
    checkForbidden(entry.path, 'manifest.files');
    if (seen.has(entry.path)) fail(`manifest.files lists ${JSON.stringify(entry.path)} twice`);
    seen.add(entry.path);
    const top = entry.path.split('/')[0];
    if (!ROOT_FILES.has(entry.path) && !ROOT_DIRS.has(top)) {
      fail(`manifest.files: ${JSON.stringify(entry.path)} is outside the whitelisted layout`);
    }
    if (!Number.isSafeInteger(entry.bytes) || entry.bytes < 0) {
      fail(`manifest.files: ${JSON.stringify(entry.path)} has an invalid byte count`);
    }
    if (typeof entry.sha256 !== 'string' || !SHA256_HEX.test(entry.sha256)) {
      fail(`manifest.files: ${JSON.stringify(entry.path)} has an invalid sha256`);
    }
    const forbiddenContent = FORBIDDEN_CONTENT.get(entry.sha256);
    if (forbiddenContent !== undefined) {
      fail(`manifest.files: ${JSON.stringify(entry.path)} carries forbidden content (${forbiddenContent})`);
    }
    if (!origins.has(entry.origin)) {
      fail(`manifest.files: ${JSON.stringify(entry.path)} has an unknown origin`);
    }
    if (!KNOWN_LICENSES.has(entry.license)) {
      fail(`manifest.files: ${JSON.stringify(entry.path)} has an unknown license`);
    }
    if (lastPath !== '' && !(lastPath < entry.path)) {
      fail('manifest.files must be sorted by path with no duplicates');
    }
    lastPath = entry.path;
  }
}

async function readMarker(directory, label) {
  const markerPath = path.join(directory, MARKER_FILE);
  let text;
  try {
    text = await readFile(markerPath, 'utf8');
  } catch (error) {
    if (error.code === 'ENOENT') fail(`${label}: ${markerPath} is missing, refusing to treat it as generated output`);
    fail(`${label}: cannot read ${markerPath}: ${error.message}`);
  }
  let marker;
  try {
    marker = JSON.parse(text);
  } catch (error) {
    fail(`${label}: ${markerPath} is not valid JSON: ${error.message}`);
  }
  if (marker === null || typeof marker !== 'object') fail(`${label}: ${markerPath} must contain an object`);
  if (marker.generator !== GENERATOR_ID) fail(`${label}: ${markerPath} was not written by ${GENERATOR_ID}`);
  if (marker.format !== MANIFEST_FORMAT) fail(`${label}: ${markerPath} has an unsupported format`);
  if (marker.package?.name !== 'pdfjs-dist') fail(`${label}: ${markerPath} does not describe pdfjs-dist`);
  if (typeof marker.package.version !== 'string' || marker.package.version.length === 0) {
    fail(`${label}: ${markerPath} has no package version`);
  }
  if (typeof marker.package.integrity !== 'string' || !SRI_SHA512.test(marker.package.integrity)) {
    fail(`${label}: ${markerPath} has no archive integrity`);
  }
  if (typeof marker.digest !== 'string' || !SHA256_HEX.test(marker.digest)) {
    fail(`${label}: ${markerPath} has an invalid digest`);
  }
  if (!Array.isArray(marker.files)) fail(`${label}: ${markerPath} has no file list`);
  for (const entry of marker.files) {
    segmentsOf(entry?.path, `${label}: ${MARKER_FILE} files[].path`);
    if (typeof entry.sha256 !== 'string' || !SHA256_HEX.test(entry.sha256)) {
      fail(`${label}: ${MARKER_FILE} records an invalid sha256 for ${JSON.stringify(entry.path)}`);
    }
    if (!Number.isSafeInteger(entry.bytes) || entry.bytes < 0) {
      fail(`${label}: ${MARKER_FILE} records an invalid size for ${JSON.stringify(entry.path)}`);
    }
  }
  if (digestOf(marker.files) !== marker.digest) {
    fail(`${label}: ${markerPath} digest does not match its own file list`);
  }
  return marker;
}

function digestOf(entries) {
  const hash = createHash('sha256');
  for (const entry of [...entries].sort((a, b) => (a.path < b.path ? -1 : a.path > b.path ? 1 : 0))) {
    hash.update(`${entry.path}\0${entry.sha256}\n`);
  }
  return hash.digest('hex');
}

async function assertDirectory(root, label, hint = '') {
  let stats;
  try {
    stats = await lstat(root);
  } catch (error) {
    if (error.code === 'ENOENT') fail(`${label}: ${root} does not exist${hint}`);
    fail(`${label}: cannot stat ${root}: ${error.message}`);
  }
  if (stats.isSymbolicLink()) fail(`${label}: ${root} is a symbolic link`);
  if (!stats.isDirectory()) fail(`${label}: ${root} is not a directory`);
  return stats;
}

async function ensureDirectory(root, label) {
  let stats;
  try {
    stats = await lstat(root);
  } catch (error) {
    if (error.code !== 'ENOENT') fail(`${label}: cannot stat ${root}: ${error.message}`);
    try {
      await mkdir(root, { recursive: true });
    } catch (mkdirError) {
      fail(`${label}: cannot create ${root}: ${mkdirError.message}`);
    }
    return assertDirectory(root, label);
  }
  if (stats.isSymbolicLink()) fail(`${label}: ${root} is a symbolic link`);
  if (!stats.isDirectory()) fail(`${label}: ${root} is not a directory`);
  return stats;
}

function joinRelative(directory, name) {
  return directory === '' ? name : `${directory}/${name}`;
}

async function walkTree(root, label) {
  await assertDirectory(root, label);
  const files = [];
  const directories = [];
  const pending = [''];
  while (pending.length > 0) {
    const relativeDirectory = pending.pop();
    const absoluteDirectory =
      relativeDirectory === '' ? root : path.join(root, ...relativeDirectory.split('/'));
    const entries = await readdir(absoluteDirectory, { withFileTypes: true });
    for (const name of sortedNames(entries.map((entry) => entry.name))) {
      const relativePath = joinRelative(relativeDirectory, name);
      const absolutePath = path.join(absoluteDirectory, name);
      const stats = await lstat(absolutePath);
      if (stats.isSymbolicLink()) {
        fail(`${label}: ${relativePath} is a symbolic link`);
      }
      if (stats.isDirectory()) {
        directories.push(relativePath);
        pending.push(relativePath);
        continue;
      }
      if (!stats.isFile()) {
        fail(`${label}: ${relativePath} is not a regular file`);
      }
      const data = await readFile(absolutePath);
      files.push({ path: relativePath, bytes: data.length, sha256: sha256(data) });
    }
  }
  files.sort((a, b) => (a.path < b.path ? -1 : a.path > b.path ? 1 : 0));
  directories.sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));
  return { files, directories };
}

function directoriesFor(entries) {
  const directories = new Set();
  for (const entry of entries) {
    const segments = entry.path.split('/');
    for (let index = 1; index < segments.length; index += 1) {
      directories.add(segments.slice(0, index).join('/'));
    }
  }
  return directories;
}

function compareFiles(actual, expected, label) {
  const expectedByPath = new Map(expected.map((entry) => [entry.path, entry]));
  const actualByPath = new Map(actual.map((entry) => [entry.path, entry]));
  const unexpected = actual.filter((entry) => !expectedByPath.has(entry.path));
  const missing = expected.filter((entry) => !actualByPath.has(entry.path));
  if (unexpected.length > 0) {
    fail(`${label}: unexpected file ${JSON.stringify(unexpected[0].path)}`);
  }
  if (missing.length > 0) {
    fail(`${label}: missing file ${JSON.stringify(missing[0].path)}`);
  }
  for (const entry of expected) {
    const found = actualByPath.get(entry.path);
    if (found.bytes !== entry.bytes) {
      fail(`${label}: ${JSON.stringify(entry.path)} is ${found.bytes} bytes, expected ${entry.bytes}`);
    }
    if (found.sha256 !== entry.sha256) {
      fail(`${label}: ${JSON.stringify(entry.path)} sha256 ${found.sha256} does not match ${entry.sha256}`);
    }
  }
}

function compareDirectories(actual, expected, label) {
  const wanted = directoriesFor(expected);
  for (const directory of actual) {
    if (!wanted.has(directory)) fail(`${label}: unexpected directory ${JSON.stringify(directory)}`);
  }
  for (const directory of wanted) {
    if (!actual.includes(directory)) fail(`${label}: missing directory ${JSON.stringify(directory)}`);
  }
}

async function verifyVendor(manifest) {
  const vendorRoot = resolveInside(APP_DIR, manifest.vendorRoot, 'manifest.vendorRoot');
  const walked = await walkTree(vendorRoot, 'vendor');
  compareFiles(walked.files, manifest.files, 'vendor');
  compareDirectories(walked.directories, manifest.files, 'vendor');
  for (const entry of walked.files) {
    checkForbidden(entry.path, 'vendor');
  }
  return vendorRoot;
}

async function verifyPublished(manifest) {
  const outputDir = resolveInside(APP_DIR, manifest.outputDir, 'manifest.outputDir');
  await assertDirectory(outputDir, 'output', '; run without --check to publish it');
  const marker = await readMarker(outputDir, 'output');
  const walked = await walkTree(outputDir, 'output');
  const published = walked.files.filter((entry) => entry.path !== MARKER_FILE);
  compareFiles(published, manifest.files, 'output');
  compareDirectories(walked.directories, manifest.files, 'output');
  compareFiles(marker.files, manifest.files, 'output marker');
  if (marker.package?.version !== manifest.package.version || marker.package?.integrity !== manifest.package.integrity) {
    fail('output: was generated from a different pdfjs-dist archive, rerun without --check');
  }
  return { outputDir, files: published };
}

async function guardExistingOutput(manifest) {
  const outputDir = resolveInside(APP_DIR, manifest.outputDir, 'manifest.outputDir');
  let stats;
  try {
    stats = await lstat(outputDir);
  } catch (error) {
    if (error.code === 'ENOENT') return;
    fail(`output: cannot stat ${outputDir}: ${error.message}`);
  }
  if (stats.isSymbolicLink()) fail(`output: ${outputDir} is a symbolic link`);
  if (!stats.isDirectory()) fail(`output: ${outputDir} exists but is not a directory`);

  const marker = await readMarker(outputDir, 'output');
  const allowed = new Set([MARKER_FILE, ...marker.files.map((entry) => entry.path), ...manifest.files.map((entry) => entry.path)]);
  const walked = await walkTree(outputDir, 'output');
  for (const entry of walked.files) {
    if (!allowed.has(entry.path)) {
      fail(`output: ${JSON.stringify(entry.path)} was not generated by ${GENERATOR_ID}, refusing to delete it`);
    }
  }
  const markerDirectories = directoriesFor(marker.files);
  const allowedDirectories = new Set([...markerDirectories, ...directoriesFor(manifest.files)]);
  for (const directory of walked.directories) {
    if (!allowedDirectories.has(directory)) {
      fail(`output: ${JSON.stringify(directory)} was not generated by ${GENERATOR_ID}, refusing to delete it`);
    }
  }
}

function markerText(manifest) {
  const files = [...manifest.files].sort((a, b) => (a.path < b.path ? -1 : a.path > b.path ? 1 : 0));
  const lines = [
    '{',
    `  "generator": ${JSON.stringify(GENERATOR_ID)},`,
    '  "format": 1,',
    '  "package": {',
    `    "name": "pdfjs-dist",`,
    `    "version": ${JSON.stringify(manifest.package.version)},`,
    `    "integrity": ${JSON.stringify(manifest.package.integrity)}`,
    '  },',
    `  "digest": ${JSON.stringify(digestOf(files))},`,
    '  "files": [',
  ];
  files.forEach((entry, index) => {
    const separator = index === files.length - 1 ? '' : ',';
    lines.push(
      `    { "path": ${JSON.stringify(entry.path)}, "bytes": ${entry.bytes}, "sha256": ${JSON.stringify(entry.sha256)} }${separator}`,
    );
  });
  lines.push('  ]', '}', '');
  return lines.join('\n');
}

async function writeTree(target, manifest) {
  const vendorRoot = resolveInside(APP_DIR, manifest.vendorRoot, 'manifest.vendorRoot');
  await mkdir(target, { recursive: true });
  for (const entry of manifest.files) {
    const source = resolveInside(vendorRoot, entry.path, 'manifest.files[].path');
    const data = await readFile(source);
    if (data.length !== entry.bytes || sha256(data) !== entry.sha256) {
      fail(`vendor: ${JSON.stringify(entry.path)} changed while publishing`);
    }
    const destination = resolveInside(target, entry.path, 'manifest.files[].path');
    await mkdir(path.dirname(destination), { recursive: true });
    await writeFile(destination, data, { flag: 'wx' });
  }
}

async function removeStaleSiblings(parent, baseName) {
  const prefixes = [`.${baseName}.stage-`, `.${baseName}.previous-`];
  for (const entry of await readdir(parent, { withFileTypes: true })) {
    if (!prefixes.some((prefix) => entry.name.startsWith(prefix))) continue;
    if (!entry.isDirectory()) continue;
    await rm(path.join(parent, entry.name), { recursive: true, force: true });
  }
}

async function publish(manifest) {
  const outputDir = resolveInside(APP_DIR, manifest.outputDir, 'manifest.outputDir');
  const parent = path.dirname(outputDir);
  await ensureDirectory(parent, 'output parent');
  await removeStaleSiblings(parent, path.basename(outputDir));
  const suffix = `${process.pid}-${randomBytes(6).toString('hex')}`;
  const staging = path.join(parent, `.${path.basename(outputDir)}.stage-${suffix}`);
  const previous = path.join(parent, `.${path.basename(outputDir)}.previous-${suffix}`);

  try {
    await writeTree(staging, manifest);
    const staged = await walkTree(staging, 'staging');
    compareFiles(staged.files, manifest.files, 'staging');
    compareDirectories(staged.directories, manifest.files, 'staging');
    await writeFile(path.join(staging, MARKER_FILE), markerText(manifest), { flag: 'wx' });

    // A directory cannot be replaced in place, so the previous output is moved
    // aside first and restored if the new tree fails to land.
    let movedAside = false;
    let existing = true;
    try {
      await lstat(outputDir);
    } catch (error) {
      if (error.code !== 'ENOENT') fail(`output: cannot stat ${outputDir}: ${error.message}`);
      existing = false;
    }
    if (existing) {
      try {
        await rename(outputDir, previous);
      } catch (error) {
        fail(`output: cannot move ${outputDir} aside: ${error.message}`);
      }
      movedAside = true;
    }
    try {
      await rename(staging, outputDir);
    } catch (error) {
      if (movedAside) await rename(previous, outputDir);
      fail(`output: cannot publish ${outputDir}: ${error.message}`);
    }
    if (movedAside) await rm(previous, { recursive: true, force: true });
  } finally {
    await rm(staging, { recursive: true, force: true });
  }

  return verifyPublished(manifest);
}

async function main() {
  const args = process.argv.slice(2);
  let checkOnly = false;
  for (const arg of args) {
    if (arg === '--check') {
      checkOnly = true;
    } else if (arg === '--help' || arg === '-h') {
      console.log(USAGE);
      return;
    } else {
      fail(`unknown argument ${JSON.stringify(arg)}\n${USAGE}`);
    }
  }

  const manifest = await readManifest();
  validateManifest(manifest);
  await verifyVendor(manifest);

  if (checkOnly) {
    const published = await verifyPublished(manifest);
    const bytes = published.files.reduce((total, entry) => total + entry.bytes, 0);
    console.log(
      `pdfjs assets verified: ${manifest.package.name} ${manifest.package.version}, ` +
        `${published.files.length} files, ${bytes} bytes`,
    );
    return;
  }

  await guardExistingOutput(manifest);
  const published = await publish(manifest);
  const bytes = published.files.reduce((total, entry) => total + entry.bytes, 0);
  console.log(
    `pdfjs assets published: ${manifest.package.name} ${manifest.package.version}, ` +
      `${published.files.length} files, ${bytes} bytes -> ${path.relative(APP_DIR, published.outputDir)}`,
  );
}

try {
  await main();
} catch (error) {
  console.error(`prepare-pdf-assets: ${error.message}`);
  process.exitCode = 1;
}
