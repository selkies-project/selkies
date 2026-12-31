/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/** The Linux installer's choice of package on a read-only `/usr`. @module */
import { createHash } from 'node:crypto';
import { mkdtempSync, mkdirSync, writeFileSync, existsSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { spawnSync } from 'node:child_process';

const root = mkdtempSync(join(tmpdir(), 'selkies-install-'));
const bin = join(root, 'bin');
mkdirSync(bin);
const payload = join(root, 'payload');
writeFileSync(payload, 'a stand-in for the release package');
const sum = createHash('sha256').update('a stand-in for the release package').digest('hex');
const manifest = join(root, 'SHA256SUMS');
const names = ['x86_64.AppImage', 'x86_64.pkg.tar.zst', 'amd64.deb', 'x86_64.rpm', 'x86_64.apk'];
writeFileSync(manifest, names.map((name) => `${sum}  selkies-2.3.2-${name}\n`).join(''));
/** Adds a stand-in command in the private PATH. */
function command(name: string, body: string): void {
    writeFileSync(join(bin, name), `#!/bin/sh\n${body}\n`, { mode: 0o755 });
}
command('findmnt', 'printf "%s\\n" "$TEST_MOUNT_OPTIONS"');
command('id', 'case "$1" in -u) echo 1000 ;; -un) echo testuser ;; *) exit 1 ;; esac');
command('uname', 'if [ "$1" = -m ]; then echo x86_64; else echo Linux; fi');
command('sudo', 'echo called > "$TEST_SUDO_MARK"');
command('apt-get', 'exit 99');
command('curl', `out=''
while [ "$#" -gt 0 ]; do
    if [ "$1" = '-o' ]; then out="$2"; shift 2; else url="$1"; shift; fi
done
case "$url" in */SHA256SUMS) cp "$TEST_MANIFEST" "$out" ;; *) cp "$TEST_PAYLOAD" "$out" ;; esac`);

// A system the installer knows by name takes the AppImage whatever its mounts are.
const named = existsSync('/run/ostree-booted') || (existsSync('/etc/os-release') && /^ID="?steamos\b/m.test(readFileSync('/etc/os-release', 'utf8')));

let failed = false;
try {
    for (const [options, wantsAppImage] of [['ro,relatime', true], ['rw,relatime', named]] as const) {
        const home = join(root, options.slice(0, 2));
        mkdirSync(home);
        const mark = join(home, 'sudo');
        const env: NodeJS.ProcessEnv = { ...process.env, HOME: home, PATH: `${bin}:${process.env.PATH}`, SELKIES_VERSION: '2.3.2', TEST_MOUNT_OPTIONS: options, TEST_SUDO_MARK: mark, TEST_MANIFEST: manifest, TEST_PAYLOAD: payload };
        delete env.SELKIES_FORMAT;
        const result = spawnSync('sh', [join(import.meta.dirname, '../../scripts/install.sh')], { env, encoding: 'utf8' });
        const app = existsSync(join(home, '.local/bin/selkies'));
        const elevated = existsSync(mark);
        const pass = result.status === 0 && app === wantsAppImage && elevated !== wantsAppImage;
        if (!pass) failed = true;
        console.log(`${pass ? 'PASS' : 'FAIL'}  [installer] ${options}: appimage=${app}, package=${elevated}, exit=${result.status}`);
    }
} finally {
    rmSync(root, { recursive: true, force: true });
}
if (failed) process.exitCode = 1;
