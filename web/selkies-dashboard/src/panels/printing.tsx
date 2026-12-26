/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

import { useState, useEffect } from "react";
import { Download, Printer } from "lucide-react";
import { Button } from "@/components/ui/button";
import { SwitchRow } from "@/panels/controls";
import { getPrefixedKey, getPrintJobs, isMobileClient, PrintJob, storeItem } from "@/utils";
import { t } from "@/i18n";

/**
 * The printing view of the overflow menu: the switch that prints each document
 * as it arrives, and the documents printed so far, each with a print and a
 * save button.
 *
 * The documents are the core's `printDocument` messages, kept in utils so
 * none is missed while the view is closed; the switch travels on the
 * `settings` message and a print on `printRequest`. A touch-first client
 * prints only from its own PDF viewer, so there each document has the save
 * button alone, and the notice each raises carries the link that opens it.
 * @module
 */

/** Renders the automatic-printing switch and the printed documents. */
export function Printing() {
    const [jobs, setJobs] = useState<PrintJob[]>(() => getPrintJobs());
    const [automatic, setAutomatic] = useState(() => {
        const saved = localStorage.getItem(getPrefixedKey("print_auto"));
        return saved !== null ? saved === 'true' : true;
    });

    useEffect(() => {
        const refresh = () => setJobs(getPrintJobs());
        window.addEventListener('printJobsChanged', refresh);
        return () => window.removeEventListener('printJobsChanged', refresh);
    }, []);

    const toggle = () => {
        const value = !automatic;
        setAutomatic(value);
        storeItem(getPrefixedKey("print_auto"), String(value));
        window.postMessage({ type: 'settings', settings: { print_auto: value } }, window.location.origin);
    };

    return (
        <div className="flex w-full min-w-[260px] flex-col gap-3 p-2">
            <SwitchRow id="printAutoToggle" label={t('sections.printing.automaticLabel')} title={t('sections.printing.automaticDetails')}
                checked={automatic} onToggle={toggle} />
            {jobs.map((job, index) => (
                <div key={job.url} className="print-job flex items-center gap-2">
                    <span id={`printJob${index}`} className="flex-1 truncate text-sm" title={job.name}>{job.name}</span>
                    {!isMobileClient && (
                        <Button variant="outline" size="icon" title={t('sections.printing.printButton')}
                            aria-label={t('sections.printing.printButton')} id={`printJob${index}Print`} aria-labelledby={`printJob${index}Print printJob${index}`}
                            onClick={() => window.postMessage({ type: 'printRequest', url: job.url }, window.location.origin)}>
                            <Printer className="h-4 w-4" />
                        </Button>
                    )}
                    <Button
                        variant="outline" 
                        size="icon" 
                        nativeButton={false}
                        render={
                            <a
                                href={job.url}
                                download={job.name}
                                target={isMobileClient ? '_blank' : undefined}
                                title={t('sections.printing.saveButton')}
                                aria-label={t('sections.printing.saveButton')}
                                id={`printJob${index}Save`}
                                aria-labelledby={`printJob${index}Save printJob${index}`}
                            />
                        }
                    >
                        <Download className="h-4 w-4" />
                    </Button>
                </div>
            ))}
        </div>
    );
}
