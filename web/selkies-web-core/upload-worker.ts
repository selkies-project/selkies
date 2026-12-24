/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
/**
 * Worker entry for uploads sent on credit: runs `lib/upload-credit.ts` off the
 * main thread. `lib/file-upload.ts` posts the uploads, one at a time, and
 * receives the reports.
 * @module
 */
import { createCreditSender, type CreditReport, type CreditUpload } from './lib/upload-credit.ts';

const upload = createCreditSender((report: CreditReport): void => { self.postMessage(report); });

/** Runs the upload the page posts. */
self.onmessage = (e: MessageEvent<CreditUpload>): void => { upload(e.data); };
