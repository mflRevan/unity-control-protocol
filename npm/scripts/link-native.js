'use strict';

// `bin` has to name a JavaScript file, because the native binary does not exist until postinstall
// downloads it. That makes every `ucp` call start Node just to spawn the real program. Once the
// binary is in place, a global npm install can skip that: point the launcher npm created at the
// binary itself. Launchers this does not recognize (local, pnpm, yarn) keep using bin/ucp.js.

const fs = require('fs');
const path = require('path');

const WINDOWS_TARGET = 'node_modules/@mflrevan/ucp/native/ucp.exe';
const JS_TARGET = /node_modules[\\/]@mflrevan[\\/]ucp[\\/]bin[\\/]ucp\.js/;

// The `"$basedir/<target>" "$@"`, `"%dp0%\<target>" %*` and `"$basedir/<target>" $args` forms are
// what npm parses to see that a launcher belongs to this package; without them the next
// `npm install -g` fails with EEXIST.
const WINDOWS_LAUNCHERS = {
  ucp: [
    '#!/bin/sh',
    '# No subprocesses on the usual path: each one costs ~50 ms under Git Bash.',
    'case "$0" in',
    '  *\\\\*) basedir=$(dirname "$(echo "$0" | sed -e \'s,\\\\,/,g\')") ;;',
    '  */*) basedir=${0%/*} ;;',
    '  *) basedir=. ;;',
    'esac',
    `exec "$basedir/${WINDOWS_TARGET}" "$@"`,
    '',
  ].join('\n'),
  'ucp.cmd': `@"%~dp0\\${WINDOWS_TARGET.replace(/\//g, '\\')}" %*\r\n`,
  'ucp.ps1': [
    '#!/usr/bin/env pwsh',
    '$basedir=Split-Path $MyInvocation.MyCommand.Definition -Parent',
    'if ($MyInvocation.ExpectingInput) {',
    `  $input | & "$basedir/${WINDOWS_TARGET}" $args`,
    '} else {',
    `  & "$basedir/${WINDOWS_TARGET}" $args`,
    '}',
    'exit $LASTEXITCODE',
    '',
  ].join('\n'),
};

// Replace in one step, so an interrupted install leaves either launcher and never half of one.
function replace(target, create) {
  const temporary = `${target}.ucp-${process.pid}`;
  try {
    create(temporary);
    fs.renameSync(temporary, target);
  } catch (error) {
    fs.rmSync(temporary, { force: true });
    throw error;
  }
}

function linkWindows(packageDir) {
  const prefix = path.resolve(packageDir, '..', '..', '..');
  const names = Object.keys(WINDOWS_LAUNCHERS);
  const ours = names.every((name) => {
    const file = path.join(prefix, name);
    return fs.existsSync(file) && JS_TARGET.test(fs.readFileSync(file, 'utf8'));
  });
  if (!ours) return false;
  for (const name of names) {
    replace(path.join(prefix, name), (file) => fs.writeFileSync(file, WINDOWS_LAUNCHERS[name]));
  }
  return true;
}

function linkPosix(packageDir) {
  // <prefix>/lib/node_modules/@mflrevan/ucp -> <prefix>/bin/ucp
  const launcher = path.resolve(packageDir, '..', '..', '..', '..', 'bin', 'ucp');
  let current;
  try {
    current = path.resolve(path.dirname(launcher), fs.readlinkSync(launcher));
  } catch {
    return false;
  }
  if (current !== path.join(packageDir, 'bin', 'ucp.js')) return false;
  const native = path.relative(path.dirname(launcher), path.join(packageDir, 'native', 'ucp'));
  replace(launcher, (file) => fs.symlinkSync(native, file));
  return true;
}

/** Returns whether the launcher now runs the binary directly. Never fails the install. */
function linkNative(packageDir, platform = process.platform) {
  try {
    return platform === 'win32' ? linkWindows(packageDir) : linkPosix(packageDir);
  } catch (error) {
    console.warn(`Keeping the Node launcher for ucp: ${error.message}`);
    return false;
  }
}

module.exports = { linkNative };
