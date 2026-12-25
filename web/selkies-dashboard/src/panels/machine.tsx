/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The panel of the virtual machine the session shows: Ctrl+Alt+Del, which the
 * client's own system keeps to itself, and the machine's reset and power
 * button, which take effect once the question about them is answered.
 * @module
 */
import { useState } from "react";
import { Keyboard, Power, RotateCcw } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { useDashboard } from "@/state/dashboard";
import { t } from "@/i18n";

/** The buttons, each with the name the core sends for it. */
const BUTTONS = [
  { name: "reset", icon: RotateCcw, label: "sections.machine.reset", question: "sections.machine.resetQuestion" },
  { name: "power", icon: Power, label: "sections.machine.power", question: "sections.machine.powerQuestion" },
];

/** Renders the three buttons and the question. */
export function Machine() {
  const { playChord } = useDashboard();
  // Kept while the dialog fades out, so that its text does not go before it.
  const [asked, setAsked] = useState(BUTTONS[0]);
  const [open, setOpen] = useState(false);
  const press = () => {
    setOpen(false);
    window.postMessage({ type: "machineButton", value: asked.name }, window.location.origin);
  };
  return (
    <div className="flex w-full flex-col gap-2 p-2">
      <Button id="machineKeys" variant="outline" className="justify-start" title={t("sections.machine.keysTitle")}
        onClick={() => playChord("Ctrl+Alt+Del")}>
        <Keyboard className="size-4" />Ctrl+Alt+Del
      </Button>
      {BUTTONS.map((button) => (
        <Button key={button.name} data-machine-button={button.name} variant="outline" className="justify-start"
          onClick={() => { setAsked(button); setOpen(true); }}>
          <button.icon className="size-4" />{t(button.label)}
        </Button>
      ))}
      <Dialog open={open} onOpenChange={setOpen}>
        <DialogContent showCloseButton={false}>
          <DialogHeader>
            <DialogTitle>{t(asked.label)}</DialogTitle>
            <DialogDescription>{t(asked.question)}</DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button variant="outline" onClick={() => setOpen(false)}>{t("fileDialog.cancel")}</Button>
            <Button id="machineConfirm" variant="destructive" onClick={press}>{t(asked.label)}</Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  );
}
