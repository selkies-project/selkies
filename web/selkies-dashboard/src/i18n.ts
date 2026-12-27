/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The translator: one dictionary per locale (`translations.ts`), to which a
 * page with panels of its own adds theirs (`addTranslations`), the locale
 * resolved once at module load from `navigator.language`, and English as the
 * fallback for a key the locale lacks. A key no dictionary has is returned as
 * written, or as the literal a caller passes in place of its variables, so a
 * misspelled key shows its English text rather than nothing. A counted phrase
 * is worded for its number as the language counts (`tn`). Loading it also
 * sets the page's language to the one it shows: the browser's tag where a
 * dictionary is written for it, else English, so `hyphens: auto` and the
 * stylesheets' `:lang()` rules read the language on screen.
 * @module
 */
import { translations, type Dictionary } from "./translations.ts";
import { isRecord } from "../../selkies-web-core/lib/narrow.ts";

/**
 * The dictionary key a browser language tag reads: its base language, so
 * `en-US` reads `en`, except Chinese, which is two written languages under
 * one base: a tag naming the Traditional script or a region that writes it
 * (Taiwan, Hong Kong, Macao) reads `zh_tw`, any other Chinese tag `zh_cn`.
 * @param langCode A BCP 47 tag.
 * @returns The dictionary key.
 */
export function resolveLocale(langCode: string = "en"): string {
    const parts = String(langCode).toLowerCase().split(/[-_]/);
    if (parts[0] === "zh") {
        return parts.slice(1).some((p) => ["hant", "tw", "hk", "mo"].includes(p)) ? "zh_tw" : "zh_cn";
    }
    return parts[0];
}

const tag = (typeof navigator !== "undefined" && navigator.language) || "en";
const locale = resolveLocale(tag);
/** The dictionaries a key is looked up in, in order. */
const tables: Record<string, Dictionary>[] = [translations];
/** The forms the language on screen words a number with (`tn`). */
const plurals = new Intl.PluralRules(translations[locale] ? locale.split("_")[0] : "en");
if (typeof document !== "undefined") document.documentElement.lang = translations[locale] ? tag : "en";

/**
 * The English text of a key, by which a reason the server gives in words is
 * found again in the language on screen.
 */
export function english(key: string): string | undefined {
    return lookup(translations.en, key);
}

/** Resolves a dotted key against a dictionary, a string or nothing. */
function lookup(table: Dictionary, key: string): string | undefined {
    let node: unknown = table;
    for (const part of key.split(".")) {
        if (!isRecord(node) || !Object.prototype.hasOwnProperty.call(node, part)) return undefined;
        node = node[part];
    }
    return typeof node === "string" ? node : undefined;
}

/** What a dotted key holds in a locale, a string or nothing. */
function find(name: string, key: string): string | undefined {
    for (const table of tables) {
        const hit = table[name] && lookup(table[name], key);
        if (hit !== undefined) return hit;
    }
    return undefined;
}

/**
 * Adds the dictionaries of panels that come with one page alone.
 * @param more One dictionary per locale, by the keys of `translations`.
 */
export function addTranslations(more: Record<string, Dictionary>): void {
    tables.push(more);
}

/** Substitutes `{name}` placeholders from `vars`, leaving unknown ones intact. */
function interpolate(text: string, vars?: Record<string, unknown>): string {
    if (!vars) return text;
    return text.replace(/\{(\w+)\}/g, (match, name: string) => (vars[name] !== undefined ? String(vars[name]) : match));
}

/**
 * Translates a dotted key.
 * @param key Dotted lookup key.
 * @param vars Values for `{name}` placeholders, or a literal to show where
 *     no dictionary has the key.
 * @returns The translated string.
 */
export function t(key: string, vars?: Record<string, unknown> | string): string {
    const literal = typeof vars === "string" ? vars : null;
    const values = typeof vars === "string" ? undefined : vars;
    const hit = find(locale, key) ?? find("en", key);
    if (hit !== undefined) return interpolate(hit, values);
    console.warn(`Translation key not found: ${key}`);
    return literal ?? key;
}

/**
 * Label variant of `t`: a label that ends in `:` (or fullwidth `：`) in the
 * dictionary is shown without it, since the controls draw their own labels.
 * @param key Dotted lookup key.
 * @param vars Values for `{name}` placeholders.
 * @returns The translated label without its trailing colon.
 */
export function tl(key: string, vars?: Record<string, unknown>): string {
    return t(key, vars).replace(/[:：]\s*$/, "");
}

/**
 * A phrase that counts, in the form its number takes in the language: the key
 * itself holds the general one, and `<key>One`, `<key>Two`, `<key>Few`, and
 * `<key>Many` the plural categories a dictionary words apart.
 * @param key Dotted lookup key of the general form.
 * @param count The number, also the value of `{count}`.
 * @returns The translated string.
 */
export function tn(key: string, count: number): string {
    const category = plurals.select(count);
    const form = `${key}${category[0].toUpperCase()}${category.slice(1)}`;
    return t(find(translations[locale] ? locale : "en", form) === undefined ? key : form, { count });
}
