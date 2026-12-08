import { describe, it, expect } from 'vitest';
import { render } from '@testing-library/react';
import { MarkdownRenderer, isBlockedImageSrc } from '../MarkdownRenderer';

/** Render `![alt](src)` and report what came out: the img src, or the alt shown in its place. */
function renderImage(src: string, props: { allowLocalImages?: boolean } = {}) {
  const { container } = render(<MarkdownRenderer content={`![pic](${src})`} {...props} />);
  const img = container.querySelector('img');
  const dropped = container.querySelector('[data-md-image-dropped]');
  return { img: img?.getAttribute('src') ?? null, dropped: dropped?.textContent ?? null };
}

/** Local or intranet hosts: dropped by default, shown only after an explicit opt-in. */
const LOCAL: Array<[string, string]> = [
  ['IPv4 loopback', 'http://127.0.0.1:9/a'],
  ['IPv4 loopback, other /8 address', 'http://127.4.5.6/a'],
  ['0.0.0.0', 'http://0.0.0.0:8080/a'],
  ['10/8', 'http://10.1.2.3/a'],
  ['172.16/12', 'http://172.20.0.1/a'],
  ['192.168/16', 'https://192.168.1.1/admin'],
  ['link-local / cloud metadata', 'http://169.254.169.254/latest/meta-data'],
  ['carrier-grade NAT', 'http://100.64.0.1/a'],
  ['localhost', 'http://localhost:1420/a'],
  ['localhost, upper case', 'http://LOCALHOST/a'],
  ['localhost, trailing dot', 'http://localhost./a'],
  ['IPv4, trailing dot', 'http://127.0.0.1./a'],
  ['a .localhost subdomain', 'http://admin.localhost/a'],
  ['decimal IPv4', 'http://2130706433/a'],
  ['hex IPv4', 'http://0x7f000001/a'],
  ['short hex IPv4', 'http://0x7f.1/a'],
  ['octal IPv4', 'http://0177.0.0.1/a'],
  ['single-label intranet name', 'http://intranet/a'],
  ['mDNS name', 'http://printer.local/a'],
  ['protocol-relative loopback', '//127.0.0.1/a'],
];

/** IPv6 literals. Checked on the predicate: in markdown the URL normaliser
 *  percent-encodes the brackets, so such an image cannot even parse (it is
 *  dropped at render, see below) - the predicate is the second line. */
const LOCAL_IPV6: Array<[string, string]> = [
  ['IPv6 loopback', 'http://[::1]:9/a'],
  ['IPv6 loopback, long form', 'http://[0:0:0:0:0:0:0:1]/a'],
  ['IPv6 unspecified', 'http://[::]/a'],
  ['IPv6 unique-local fd', 'http://[fd12:3456::1]/a'],
  ['IPv6 unique-local fc', 'http://[fc00::1]/a'],
  ['IPv6 link-local', 'http://[fe80::1]/a'],
  ['IPv4-mapped IPv6 loopback', 'http://[::ffff:127.0.0.1]/a'],
  ['IPv4-mapped IPv6 private', 'http://[::ffff:192.168.0.1]/a'],
];

/** Never rendered, opt-in or not. */
const NEVER: Array<[string, string]> = [
  ['data: (react-markdown empties the scheme)', 'data:image/png;base64,AAAA'],
  ['javascript:', 'javascript:alert(1)'],
  ['file:', 'file:///C:/Windows/win.ini'],
];

const KEPT: Array<[string, string]> = [
  ['public https host', 'https://cdn.simpleicons.org/github'],
  ['public http host', 'http://example.com/a.png'],
  ['Tauri asset protocol host', 'http://asset.localhost/C%3A%2Fx.png'],
  ['app origin on Windows', 'https://tauri.localhost/icon.png'],
  ['relative path, the app origin', '/icons/a.png'],
  ['bare relative path', 'img/a.png'],
  ['public IPv4', 'http://93.184.216.34/a.png'],
  ['172 outside the /12', 'http://172.32.0.1/a.png'],
];

describe('isBlockedImageSrc', () => {
  it.each([...LOCAL, ...LOCAL_IPV6])('blocks %s by default', (_label, src) => {
    expect(isBlockedImageSrc(src, false)).toBe(true);
  });

  it.each([...LOCAL, ...LOCAL_IPV6])('lets an opted-in caller show %s', (_label, src) => {
    expect(isBlockedImageSrc(src, true)).toBe(false);
  });

  it('keeps a public IPv6 host', () => {
    expect(isBlockedImageSrc('http://[2606:4700::1111]/a.png', false)).toBe(false);
  });

  it.each(KEPT)('keeps %s', (_label, src) => {
    expect(isBlockedImageSrc(src, false)).toBe(false);
  });

  it('drops an empty or missing src', () => {
    expect(isBlockedImageSrc('', false)).toBe(true);
    expect(isBlockedImageSrc(undefined, true)).toBe(true);
  });
});

describe('MarkdownRenderer image src', () => {
  it.each([...LOCAL, ...NEVER, ['IPv6 loopback', 'http://[::1]:9/a']])(
    'drops %s and shows the alt text instead',
    (_label, src) => {
      const out = renderImage(src);
      expect(out.img).toBeNull();
      expect(out.dropped).toBe('pic');
    },
  );

  it.each(KEPT)('keeps %s', (_label, src) => {
    const out = renderImage(src);
    expect(out.img).toBe(src);
    expect(out.dropped).toBeNull();
  });

  it('a dropped image with no alt text renders nothing at all', () => {
    const { container } = render(<MarkdownRenderer content="![](http://127.0.0.1:9/a)" />);
    expect(container.querySelector('img')).toBeNull();
    expect(container.querySelector('[data-md-image-dropped]')).toBeNull();
  });

  it('a caller that opts in may show loopback and private-range images', () => {
    expect(renderImage('http://127.0.0.1:9/a', { allowLocalImages: true }).img).toBe('http://127.0.0.1:9/a');
    expect(renderImage('http://10.0.0.1/a', { allowLocalImages: true }).img).toBe('http://10.0.0.1/a');
  });

  it.each(NEVER)('opting in does not widen the scheme set: %s', (_label, src) => {
    expect(renderImage(src, { allowLocalImages: true }).img).toBeNull();
  });

  it('links are untouched by the image rule', () => {
    const { container } = render(<MarkdownRenderer content="[go](https://example.com/x)" />);
    expect(container.querySelector('a')?.getAttribute('href')).toBe('https://example.com/x');
  });
});
