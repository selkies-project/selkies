/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * An agent from outside, as the browser suites play one: a client of the Model
 * Context Protocol, over HTTP as the session's server speaks it.
 * @module
 */
import { fields, isRecord, type Fields } from '../../web/selkies-web-core/lib/narrow.ts';

/** The revision of the protocol it speaks. */
const VERSION = '2026-07-28';

/** What one call of a tool came to. */
export interface Outcome {
    text: string;
    failed: boolean;
    picture: boolean;
    ms: number;
}

/** What one request came to. */
export interface Answer { status: number; result: Fields }

/** The objects of a list. */
const listed = (value: unknown): Fields[] => (Array.isArray(value) ? value.filter(isRecord) : []);

/**
 * Reads the result of a tool's call.
 * @param result The result.
 * @param ms How long it took.
 * @returns What it came to.
 */
export function outcomeOf(result: Fields, ms = 0): Outcome {
    const content = listed(result.content);
    return {
        text: content.map(({ text }) => (typeof text === 'string' ? text : '')).join('\n'), failed: result.isError !== false,
        picture: content.some(({ type, mimeType }) => type === 'image' && mimeType === 'image/png'), ms,
    };
}

/** An agent's own client, which keeps nothing between its requests. */
export class Agent {
    readonly #address: string;
    readonly #key: string;
    #last = 0;

    constructor(address: string, key: string) {
        this.#address = address;
        this.#key = key;
    }

    /** Sends one request and returns its answer. */
    async ask(method: string, params: Record<string, unknown> = {}): Promise<Answer> {
        this.#last += 1;
        const response = await fetch(this.#address, {
            method: 'POST',
            headers: {
                Authorization: `Bearer ${this.#key}`, 'Content-Type': 'application/json', Accept: 'application/json, text/event-stream',
                'MCP-Protocol-Version': VERSION, 'Mcp-Method': method, ...(typeof params.name === 'string' ? { 'Mcp-Name': params.name } : {}),
            },
            body: JSON.stringify({
                jsonrpc: '2.0', id: this.#last, method,
                params: {
                    ...params,
                    _meta: {
                        'io.modelcontextprotocol/protocolVersion': VERSION, 'io.modelcontextprotocol/clientCapabilities': {},
                        'io.modelcontextprotocol/clientInfo': { name: 'selkies-tests', version: '1' },
                    },
                },
            }),
        });
        const body: unknown = await response.json().catch(() => ({}));
        return { status: response.status, result: fields(fields(body).result) };
    }

    /** The names of the tools it is offered. */
    async tools(): Promise<string[]> {
        return listed((await this.ask('tools/list')).result.tools).map(({ name }) => String(name));
    }

    /** Calls one tool. */
    async call(name: string, args: Record<string, unknown> = {}): Promise<Outcome> {
        const began = Date.now();
        const { result } = await this.ask('tools/call', { name, arguments: args });
        return outcomeOf(result, Date.now() - began);
    }
}
