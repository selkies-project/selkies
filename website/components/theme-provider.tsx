'use client';

import { ThemeProvider as NextThemesProvider } from 'next-themes';
import type { ComponentProps } from 'react';

/**
 * Theme provider with a script tag type React 19 accepts on the client.
 *
 * `next-themes` renders an inline script that applies the saved theme before
 * paint. The server HTML keeps that script executable; a client-side render
 * gets a data block, which React 19 does not warn about when a component
 * renders a script tag. This is a workaround for next-themes 0.4.6 on React 19.
 */
export function ThemeProvider(props: ComponentProps<typeof NextThemesProvider>) {
  const type = typeof window === 'undefined' ? 'text/javascript' : 'application/json';
  return (
    <NextThemesProvider
      {...props}
      scriptProps={{ ...(props.scriptProps ?? {}), type }}
    />
  );
}
