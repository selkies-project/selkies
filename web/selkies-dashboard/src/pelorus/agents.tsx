/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The agents let in from outside: the list with what each may do, the form
 * one is let in with, and the address and key it is given. The server gives a
 * key once, so it stays on screen until the next is made or the panel closes.
 * @module
 */
import * as React from "react";
import { Copy, Plus, Trash2 } from "lucide-react";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Switch } from "@/components/ui/switch";
import { t } from "@/i18n";
import { letAgentIn, listAgents, revokeAgent, type AgentAccess } from "@/pelorus/api";

/** A value to hand to an agent, with a button that copies it. */
function Given({ id, label, value }: { id: string; label: string; value: string }) {
  const field = React.useRef<HTMLInputElement>(null);
  const copy = () => {
    field.current?.select();
    // Off HTTPS a page has no clipboard to write; the text is selected for the person to copy.
    if (window.isSecureContext) void navigator.clipboard.writeText(value).catch(() => undefined);
  };
  return (
    <div className="flex min-w-0 flex-col gap-1.5">
      <Label htmlFor={id} className="text-sm">{label}</Label>
      <div className="flex gap-2">
        <Input id={id} ref={field} readOnly value={value} className="font-mono text-xs" onFocus={(event) => { event.target.select(); }} />
        <Button type="button" variant="outline" size="icon" title={t("pelorus.agentCopy")} aria-label={`${t("pelorus.agentCopy")}: ${label}`} onClick={copy}><Copy /></Button>
      </div>
    </div>
  );
}

/** When an agent was last at work, in the page's language. */
function lastAtWork({ last }: AgentAccess): string {
  if (last === null) return t("pelorus.agentNever");
  const when = new Date(last * 1000).toLocaleString(document.documentElement.lang || undefined, { dateStyle: "medium", timeStyle: "short" });
  return t("pelorus.agentLast", { when });
}

/** Renders the agents let in, and lets one in or takes its key back. */
export function AgentAccessSettings({ base }: { base: string }) {
  const [agents, setAgents] = React.useState<AgentAccess[] | null>(null);
  const [name, setName] = React.useState("");
  const [acts, setActs] = React.useState(false);
  const [pictures, setPictures] = React.useState(false);
  const [given, setGiven] = React.useState<{ id: string; address: string; token: string } | null>(null);
  const [error, setError] = React.useState<string | null>(null);
  const id = React.useId();

  const failed = React.useCallback((failure: unknown) => { setError(failure instanceof Error ? failure.message : String(failure)); }, []);
  React.useEffect(() => {
    let mounted = true;
    listAgents(base).then((list) => { if (mounted) setAgents(list); }, (failure: unknown) => { if (mounted) failed(failure); });
    return () => { mounted = false; };
  }, [base, failed]);

  const letIn = async () => {
    setError(null);
    try {
      const { token, ...agent } = await letAgentIn(base, name.trim(), acts, pictures);
      const address = new URL(`${base}/mcp`, document.baseURI).href;
      setGiven({ id: agent.id, address, token });
      setName("");
      setAgents((list) => [...(list ?? []), agent]);
    } catch (failure) {
      failed(failure);
    }
  };
  const revoke = async (agent: AgentAccess) => {
    setError(null);
    try {
      await revokeAgent(base, agent.id);
    } catch (failure) {
      failed(failure);
    }
    setGiven((shown) => (shown?.id === agent.id ? null : shown));
    await listAgents(base).then(setAgents, failed);
  };

  return (
    <div className="flex flex-col gap-5 text-sm">
      <p className="text-muted-foreground">{t("pelorus.agentsHint")}</p>
      <div className="flex flex-col gap-2">
        {agents?.length === 0 && <p>{t("pelorus.agentsNone")}</p>}
        {agents?.map((agent) => (
          <div key={agent.id} className="flex items-center gap-3 rounded-lg border border-border bg-card px-3 py-2">
            <div className="flex min-w-0 flex-1 flex-col">
              <span className="truncate font-medium" title={agent.name}>{agent.name}</span>
              <span className="truncate text-xs text-muted-foreground">{lastAtWork(agent)}</span>
            </div>
            {agent.sees && <Badge variant="secondary">{t("pelorus.vision")}</Badge>}
            <Badge variant="secondary">{t(agent.acts ? "pelorus.agentLooksAndActs" : "pelorus.agentLooksOnly")}</Badge>
            <Button variant="ghost" size="icon-sm" className="hover:text-destructive" title={t("pelorus.agentRevoke")} aria-label={`${t("pelorus.agentRevoke")}: ${agent.name}`}
              onClick={() => void revoke(agent)}><Trash2 /></Button>
          </div>
        ))}
      </div>
      {given && (
        <div className="flex flex-col gap-3 rounded-lg border border-border p-3">
          <Given id={`${id}-address`} label={t("pelorus.agentAddress")} value={given.address} />
          <Given id={`${id}-key`} label={t("pelorus.agentKey")} value={given.token} />
          <p role="status">{t("pelorus.agentKeyOnce")}</p>
        </div>
      )}
      <form className="flex flex-col gap-3 border-t border-border pt-4" onSubmit={(event) => { event.preventDefault(); void letIn(); }}>
        <div className="flex flex-col gap-1.5">
          <Label htmlFor={`${id}-name`} className="text-sm">{t("pelorus.name")}</Label>
          <Input id={`${id}-name`} value={name} maxLength={80} required onChange={(event) => { setName(event.target.value); }} />
        </div>
        <label htmlFor={`${id}-acts`} className="flex cursor-pointer items-center justify-between gap-3 rounded-lg border border-border px-3 py-2.5">
          <span className="font-medium">{t("pelorus.agentActs")}</span>
          <Switch id={`${id}-acts`} checked={acts} onCheckedChange={setActs} />
        </label>
        <label htmlFor={`${id}-pictures`} className="flex cursor-pointer items-center justify-between gap-3 rounded-lg border border-border px-3 py-2.5">
          <span className="font-medium">{t("pelorus.vision")}</span>
          <Switch id={`${id}-pictures`} checked={pictures} onCheckedChange={setPictures} />
        </label>
        {error && <div role="alert" className="rounded-lg border border-destructive/50 bg-destructive/10 px-3 py-2">{error}</div>}
        <div className="flex justify-end"><Button type="submit" disabled={!name.trim()}><Plus />{t("pelorus.agentAdd")}</Button></div>
      </form>
    </div>
  );
}
