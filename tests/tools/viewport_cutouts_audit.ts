/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Which pages reach under a phone's notch and home indicator: the browser puts
 * a page there as soon as its viewport tag says `viewport-fit=cover`, and only
 * the Rust interface keeps its controls clear of them. So no page the build
 * takes says it, and the interface adds it as it mounts and takes it back.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import { readFileSync } from 'node:fs';
import { join } from 'node:path';

import { coverCutouts } from '../../web/selkies-dashboard/src/rust-ui/cutouts.ts';

const DASHBOARD = join(import.meta.dirname, '..', '..', 'web', 'selkies-dashboard');
let failed = 0;

/** Prints one check's line and counts it. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
  if (!ok) failed++;
  console.log(`${ok ? 'PASS' : 'FAIL'}  [viewport-cutouts] ${label}  ${typeof detail === 'string' ? detail : JSON.stringify(detail)}`);
}

/** The content of a page's viewport tag. */
function viewportOf(page: string): string {
  return /<meta name="viewport" content="([^"]*)"/.exec(readFileSync(join(DASHBOARD, page), 'utf8'))?.[1] ?? '';
}

for (const page of ['index.html', 'pelorus/index.html']) {
  const content = viewportOf(page);
  check(`${page} stays clear of the cutouts`, content.includes('width=device-width') && !content.includes('viewport-fit'), content);
}

const tag = { content: viewportOf('index.html') };
const page = { querySelector: (selector: string) => (selector === 'meta[name="viewport"]' ? tag : null) };
const before = tag.content;
const uncover = coverCutouts(page);
check('the interface has its page reach under them', tag.content.startsWith(before) && /,\s*viewport-fit=cover$/.test(tag.content), tag.content);
uncover();
check('and puts the tag back as it goes', tag.content === before, tag.content);

const mount = readFileSync(join(DASHBOARD, 'src', 'rust-ui', 'mount.ts'), 'utf8');
check('the mount does both', mount.includes('= coverCutouts(document)') && mount.includes('uncoverCutouts();'));

console.log(failed ? `${failed} failed` : 'all passed');
process.exit(failed ? 1 : 0);
