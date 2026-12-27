import { RootProvider } from 'fumadocs-ui/provider/next';
import type { Metadata } from 'next';
import localFont from 'next/font/local';
import { siteDescription, siteName, siteUrl, withBasePath } from '@/lib/shared';
import './global.css';

// From npm, as next/font/google fetches them at every build and ends it where
// Google does not answer.
const roboto = localFont({
  src: '../node_modules/@fontsource-variable/roboto/files/roboto-latin-wght-normal.woff2',
  weight: '100 900',
  variable: '--font-roboto',
});
const robotoMono = localFont({
  src: '../node_modules/@fontsource-variable/roboto-mono/files/roboto-mono-latin-wght-normal.woff2',
  weight: '100 700',
  variable: '--font-roboto-mono',
});
// The superscripts of a table's notes and the arrows, loaded by a page that has one.
const robotoMath = localFont({
  src: '../node_modules/@fontsource-variable/roboto/files/roboto-math-wght-normal.woff2',
  weight: '100 900',
  variable: '--font-roboto-math',
  preload: false,
  adjustFontFallback: false,
  declarations: [{ prop: 'unicode-range', value: 'U+2070-2071, U+2074-209C, U+2190, U+2192, U+2194-21FF, U+2200-2211, U+2213-2214, U+2216-22FF' }],
});

export const metadata: Metadata = {
  metadataBase: new URL(siteUrl),
  title: { template: `%s | ${siteName}`, default: siteName },
  description: siteDescription,
  icons: { icon: withBasePath('/assets/logo/favicon.ico') },
};

export default function Layout({ children }: LayoutProps<'/'>) {
  return (
    <html
      lang="en"
      className={`${roboto.variable} ${robotoMono.variable} ${robotoMath.variable}`}
      suppressHydrationWarning
    >
      <body className="flex flex-col min-h-screen">
        <RootProvider
          search={{
            // A static export has no search server, so the index ships to the
            // browser and is queried there.
            options: { type: 'static', api: withBasePath('/api/search') },
          }}
        >
          {children}
        </RootProvider>
      </body>
    </html>
  );
}
