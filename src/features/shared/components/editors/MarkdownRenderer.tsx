import {
  isValidElement,
  useMemo,
  useState,
  type ReactElement,
  type ReactNode,
} from 'react';
import ReactMarkdown from 'react-markdown';
import remarkGfm from 'remark-gfm';
import rehypeHighlight from 'rehype-highlight';
import type { Components, Options as ReactMarkdownOptions } from 'react-markdown';

/** remark plugin list, typed through react-markdown so this file never names
 *  `unified` - a transitive dependency, not a declared one. */
type PluggableList = NonNullable<ReactMarkdownOptions['remarkPlugins']>;
import { WrapText, ChevronsUpDown, ChevronsDownUp } from 'lucide-react';
import { sanitizeExternalUrl } from '@/lib/utils/sanitizers/sanitizeUrl';
import { silentCatch } from '@/lib/silentCatch';
import { CopyButton } from '@/features/shared/components/buttons/CopyButton';
import { useTranslation } from '@/i18n/useTranslation';
import {
  markdownDensity,
  type MarkdownDensity,
  type MarkdownVariant,
} from './markdownVariants';


interface MarkdownRendererProps {
  content: string;
  className?: string;
  /**
   * Reading density for the surface this markdown sits on — see
   * `markdownVariants.ts`. Omitted means `default`, which is byte-for-byte the
   * treatment this component has always emitted, so no existing call site
   * changes. Prefer a variant over a `className` full of `[&_p]:…` overrides:
   * a descendant-selector override CANNOT carry a `typo-*` token (they are
   * plain CSS classes, not Tailwind utilities, so no arbitrary variant is ever
   * generated for them) and the type half of such a class string is silently
   * dropped.
   */
  variant?: MarkdownVariant;
  /**
   * Opt-in: render fenced code blocks with a header bar (language label +
   * copy button), the way Claude.ai / ChatGPT present code. Off by default
   * so the ~20 other MarkdownRenderer call sites stay bare; the Athena chat
   * passes it on.
   */
  codeBlockActions?: boolean;
  /**
   * Opt-in interception for RELATIVE links (external `scheme:` links keep the
   * default sanitized `target="_blank"` behavior). Without this prop a
   * relative href fails `sanitizeExternalUrl` and renders as dead text —
   * unchanged for every existing call site. With it, a relative link becomes
   * clickable, the click is always prevented (a webview must never actually
   * navigate to a repo-relative path), and the handler decides what happens.
   * Return `true` when handled — callers that return `false` are expected to
   * surface the miss themselves (e.g. a toast), never let it look like a
   * working link that does nothing.
   */
  onLinkClick?: (href: string) => boolean;
  /**
   * Extension point: extra remark plugins, run AFTER remark-gfm. Omitted, the
   * pipeline is exactly what it always was. `RichMarkdown` uses this to add
   * its tag layer without this renderer knowing the tags exist - which is what
   * keeps SurfaceRenderer (which renders plain markdown through this file) and
   * RichMarkdown (which renders surface blocks) from importing each other.
   */
  remarkPlugins?: PluggableList;
  /**
   * Extension point: element renderers merged OVER the built-in ones. Pass a
   * stable object (memoised, or module-level): a new component identity on
   * every render would remount every element it covers.
   */
  components?: Components;
  /**
   * Opt-in: let `![](…)` images point at loopback, private-range, link-local
   * and intranet hosts. Off by default because most markdown here is written
   * by a model (or by a page or document a model read): an image the renderer
   * emits is a GET the app issues the moment the text renders, and the CSP
   * admits `http://127.0.0.1:*`. Pass it only where the content is the
   * operator's own; see `isBlockedImageSrc` for exactly what it unlocks.
   */
  allowLocalImages?: boolean;
}

/** A relative src resolves against this; seeing it back means "same origin". */
const RELATIVE_BASE_HOST = 'relative-src.invalid';

/**
 * The two loopback names that are the app itself, not a local service: the
 * Tauri asset protocol (`convertFileSrc`, CSP-listed) and the app origin on
 * Windows. A webview serves both without a network request.
 */
const APP_LOOPBACK_HOSTS = new Set(['asset.localhost', 'tauri.localhost']);

/** Suffixes that only ever name something on the local network. */
const INTRANET_SUFFIXES = ['.localhost', '.local', '.internal', '.lan', '.home.arpa', '.intranet', '.corp'];

function isPrivateIPv4(host: string): boolean {
  const m = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(host);
  if (!m) return false;
  const [a, b] = [Number(m[1]), Number(m[2])];
  return (
    a === 0 || // "this network", 0.0.0.0 reaches loopback listeners
    a === 10 ||
    a === 127 ||
    (a === 100 && b >= 64 && b <= 127) || // carrier-grade NAT
    (a === 169 && b === 254) || // link-local
    (a === 172 && b >= 16 && b <= 31) ||
    (a === 192 && b === 168) ||
    (a === 198 && (b === 18 || b === 19)) || // benchmarking, used on LANs
    a >= 224 // multicast and reserved
  );
}

function isPrivateIPv6(bracketed: string): boolean {
  const h = bracketed.slice(1, -1).toLowerCase();
  if (h === '::1' || h === '::') return true;
  // IPv4-mapped: the URL parser writes `::ffff:127.0.0.1` as `::ffff:7f00:1`.
  const mapped = /^::ffff:([0-9a-f]{1,4}):([0-9a-f]{1,4})$/.exec(h);
  if (mapped) {
    const hi = parseInt(mapped[1]!, 16);
    const lo = parseInt(mapped[2]!, 16);
    return isPrivateIPv4(`${hi >> 8}.${hi & 255}.${lo >> 8}.${lo & 255}`);
  }
  const first = parseInt(h.split(':')[0] || '0', 16);
  return (
    (first & 0xfe00) === 0xfc00 || // unique-local fc00::/7
    (first & 0xffc0) === 0xfe80 // link-local fe80::/10
  );
}

/**
 * Should this image src be dropped? Decided on the host the WHATWG URL parser
 * produces, which is the host the webview would actually contact: it already
 * folds decimal (`2130706433`), hex (`0x7f.1`) and octal (`0177.0.0.1`) IPv4
 * forms to dotted quads, and `\\` / `//` tricks to a host. A relative src
 * stays on the app's own origin and is kept. Only http(s) and `blob:` can
 * survive; react-markdown's own URL transform has already emptied every other
 * scheme (including `data:`), and an empty src is dropped too.
 */
export function isBlockedImageSrc(src: string | undefined, allowLocal: boolean): boolean {
  if (!src) return true;
  let url: URL;
  try {
    url = new URL(src, `https://${RELATIVE_BASE_HOST}/`);
  } catch {
    return true;
  }
  if (url.protocol === 'blob:') return false;
  if (url.protocol !== 'http:' && url.protocol !== 'https:') return true;
  const host = url.hostname.toLowerCase().replace(/\.+$/, '');
  if (host === RELATIVE_BASE_HOST || APP_LOOPBACK_HOSTS.has(host)) return false;
  if (allowLocal) return false;
  if (host.startsWith('[')) return isPrivateIPv6(host);
  if (isPrivateIPv4(host)) return true;
  if (host === 'localhost' || !host.includes('.')) return true; // single label = intranet name
  return INTRANET_SUFFIXES.some((s) => host.endsWith(s));
}

/**
 * Flatten a React node tree to its text content. rehype-highlight replaces a
 * code block's plain-string child with an array of `<span class="hljs-…">`
 * tokens, so the copy button can't just read `children` as a string — it has
 * to walk the highlighted element tree.
 */
function extractText(node: ReactNode): string {
  if (node == null || typeof node === 'boolean') return '';
  if (typeof node === 'string' || typeof node === 'number') return String(node);
  if (Array.isArray(node)) return node.map(extractText).join('');
  if (isValidElement(node)) {
    return extractText((node.props as { children?: ReactNode }).children);
  }
  return '';
}

/** A fenced block taller than this collapses by default with an expander. */
const LONG_CODE_LINES = 16;

/**
 * Chrome for a fenced code block when `codeBlockActions` is on: a header bar
 * (language label + collapse toggle + line-wrap toggle + copy) over the code.
 * Per-block state: wrap toggles horizontal-scroll vs soft-wrap; long blocks
 * (> LONG_CODE_LINES) start collapsed under a height cap with a gradient
 * "show all N lines" strip, so a wall of code never dominates the transcript.
 */
function CodeBlockShell({
  lang,
  codeText,
  children,
}: {
  lang?: string;
  codeText: string;
  children: ReactNode;
}) {
  const { t, tx } = useTranslation();
  const [wrap, setWrap] = useState(false);
  const lineCount = useMemo(
    () => (codeText ? codeText.split('\n').length : 0),
    [codeText],
  );
  const collapsible = lineCount > LONG_CODE_LINES;
  const [collapsed, setCollapsed] = useState(true);
  const isCollapsed = collapsible && collapsed;

  return (
    <div className="my-3 rounded-xl border border-primary/10 bg-background/60 overflow-hidden">
      <div className="flex items-center justify-between gap-2 px-3 py-1.5 border-b border-primary/10 bg-foreground/[0.03]">
        <span className="typo-caption font-mono lowercase tracking-wide text-primary/80">
          {lang}
        </span>
        <div className="flex items-center gap-0.5">
          {collapsible && (
            <button
              type="button"
              onClick={() => setCollapsed((c) => !c)}
              // It shows or hides the rest of the block: a disclosure, so it
              // reports aria-expanded (aria-pressed is for an on/off setting,
              // which is what the wrap toggle beside it is).
              aria-expanded={!collapsed}
              aria-label={collapsed ? t.shared.code_expand_block : t.shared.code_collapse_block}
              title={collapsed ? t.shared.code_expand_block : t.shared.code_collapse_block}
              className="p-1.5 rounded-lg text-foreground hover:text-foreground/80 hover:bg-secondary/50 transition-colors focus-ring"
              data-testid="companion-code-collapse-toggle"
            >
              {collapsed ? (
                <ChevronsUpDown className="w-3.5 h-3.5" />
              ) : (
                <ChevronsDownUp className="w-3.5 h-3.5" />
              )}
            </button>
          )}
          <button
            type="button"
            onClick={() => setWrap((w) => !w)}
            aria-pressed={wrap}
            aria-label={t.shared.code_toggle_wrap}
            title={t.shared.code_toggle_wrap}
            className={`p-1.5 rounded-lg transition-colors focus-ring ${
              wrap
                ? 'text-primary bg-primary/10'
                : 'text-foreground hover:text-foreground/80 hover:bg-secondary/50'
            }`}
          >
            <WrapText className="w-3.5 h-3.5" />
          </button>
          {codeText && <CopyButton text={codeText} iconSize="w-3.5 h-3.5" />}
        </div>
      </div>
      <div className={`relative ${isCollapsed ? 'max-h-72 overflow-hidden' : ''}`}>
        <pre className={`m-0 ${wrap ? 'whitespace-pre-wrap break-words' : 'overflow-x-auto'}`}>
          {children}
        </pre>
        {isCollapsed && (
          <button
            type="button"
            onClick={() => setCollapsed(false)}
            className="absolute inset-x-0 bottom-0 flex items-end justify-center pt-10 pb-2 typo-caption text-primary hover:text-primary/80 bg-gradient-to-t from-background via-background/85 to-transparent focus-ring"
            data-testid="companion-code-expand"
          >
            {tx(t.shared.code_show_lines, { count: lineCount })}
          </button>
        )}
      </div>
    </div>
  );
}

/** Inline bar chart for ```chart code blocks. Expects label:value lines. */
function InlineBarChart({ raw }: { raw: string }) {
  const entries = raw
    .split('\n')
    .map((l) => l.trim())
    .filter(Boolean)
    .map((l) => {
      const [label, ...rest] = l.split(':');
      const val = parseFloat(rest.join(':').trim());
      return { label: label?.trim() ?? '', value: isNaN(val) ? 0 : val };
    })
    .filter((e) => e.label);
  const max = Math.max(...entries.map((e) => e.value), 1);

  if (entries.length === 0) return <pre className="typo-code text-foreground">{raw}</pre>;

  return (
    <div className="my-3 space-y-2 p-3.5 rounded-xl border border-primary/10 bg-secondary/20">
      {entries.map((e, i) => {
        const pct = (e.value / max) * 100;
        const isMax = e.value === max;
        return (
          <div key={i} className="flex items-center gap-3">
            <span className="typo-caption text-foreground w-28 truncate text-right">{e.label}</span>
            <div className="flex-1 h-6 rounded-md bg-foreground/[0.06] overflow-hidden">
              <div
                className={`h-full rounded-md transition-all duration-500 ${
                  isMax
                    ? 'bg-gradient-to-r from-primary to-accent'
                    : 'bg-gradient-to-r from-primary/50 to-primary/75'
                }`}
                // Floor non-zero bars at 3% so small-but-present values stay visible.
                style={{ width: `${e.value > 0 ? Math.max(pct, 3) : 0}%` }}
              />
            </div>
            <span
              className={`typo-code w-14 text-right ${isMax ? 'text-primary' : 'text-foreground'}`}
            >
              {e.value}
            </span>
          </div>
        );
      })}
    </div>
  );
}

/** Strip <thinking>, [META], and similar meta-information blocks from content.
 *  Also normalize raw content for consistent rendering. */
function filterMetaContent(content: string): string {
  let cleaned = content
    .replace(/<thinking>[\s\S]*?<\/thinking>/gi, '')
    .replace(/\[META\][\s\S]*?\[\/META\]/gi, '')
    .replace(/---\s*meta\s*---[\s\S]*?---\s*end\s*meta\s*---/gi, '')
    .trim();

  // If the entire content looks like a JSON object/array and isn't already in a code fence, wrap it
  if (/^\s*[[{]/.test(cleaned) && /[\]}]\s*$/.test(cleaned) && !cleaned.includes('```')) {
    try {
      const parsed = JSON.parse(cleaned);
      cleaned = '```json\n' + JSON.stringify(parsed, null, 2) + '\n```';
    } catch (err) { silentCatch("features/shared/components/editors/MarkdownRenderer:catch1")(err); }
  }

  return cleaned;
}

function buildComponents(
  codeBlockActions: boolean,
  d: MarkdownDensity,
  onLinkClick?: (href: string) => boolean,
  allowLocalImages = false,
): Components {
  return {
  // Every class string below comes from the density spec (markdownVariants.ts)
  // so a surface picks its treatment by name instead of by pasting descendant
  // selectors over this component. `default` reproduces what this file used to
  // hard-code, element for element.
  h1: ({ children }) => <h1 className={d.h1}>{children}</h1>,
  h2: ({ children }) => <h2 className={d.h2}>{children}</h2>,
  h3: ({ children }) => <h3 className={d.h3}>{children}</h3>,
  p: ({ children }) => <p className={d.p}>{children}</p>,
  // Forward the node's own className so remark-gfm's `contains-task-list` /
  // `task-list-item` markers survive (the chat scopes task-list styling off
  // them; the classes are inert on every other call site).
  ul: ({ className, children }) => (
    <ul className={`${d.ul}${className ? ` ${className}` : ''}`}>{children}</ul>
  ),
  ol: ({ children }) => <ol className={d.ol}>{children}</ol>,
  li: ({ className, children }) => (
    <li className={`${d.li}${className ? ` ${className}` : ''}`}>{children}</li>
  ),
  code: ({ className, children, ...props }) => {
    const isChart = className?.includes('language-chart');
    if (isChart) {
      return <InlineBarChart raw={String(children).replace(/\n$/, '')} />;
    }
    const isBlock = className?.includes('language-');
    if (isBlock) {
      // With codeBlockActions the <pre> wrapper supplies the border/bg and
      // header bar, so the code element stays minimal; otherwise it carries
      // its own block chrome (unchanged for every non-chat call site).
      return (
        <code
          className={`${codeBlockActions ? d.codeBlockBare : d.codeBlock} ${className || ''}`}
          {...props}
        >
          {children}
        </code>
      );
    }
    return (
      <code className={d.code} {...props}>
        {children}
      </code>
    );
  },
  pre: ({ children }) => {
    if (!codeBlockActions) return <pre className={d.pre}>{children}</pre>;
    // Header bar: language label + wrap toggle + copy. Every fenced and
    // indented block is wrapped in <pre>, so owning the chrome here (not in
    // `code`) means even a no-language block still gets the header + a real
    // <pre>. The inner <code> element carries the language class and the
    // (highlight-tokenized) text in its props.
    const codeEl = isValidElement(children)
      ? (children as ReactElement<{ className?: string; children?: ReactNode }>)
      : null;
    const lang = /language-(\w+)/.exec(codeEl?.props?.className ?? '')?.[1];
    const codeText = extractText(codeEl?.props?.children).replace(/\n$/, '');
    return (
      <CodeBlockShell lang={lang} codeText={codeText}>
        {children}
      </CodeBlockShell>
    );
  },
  blockquote: ({ children }) => <blockquote className={d.blockquote}>{children}</blockquote>,
  table: ({ children }) => <table className={d.table}>{children}</table>,
  th: ({ children }) => <th className={d.th}>{children}</th>,
  td: ({ children }) => <td className={d.td}>{children}</td>,
  a: ({ href, children }) => {
    // Relative link + an interceptor: hand it over. Always preventDefault —
    // a repo-relative href must never actually navigate the webview.
    if (onLinkClick && href && !/^[a-z][a-z0-9+.-]*:/i.test(href)) {
      return (
        <a
          href={href}
          className={d.a}
          onClick={(e) => {
            e.preventDefault();
            onLinkClick(href);
          }}
        >
          {children}
        </a>
      );
    }
    const safeHref = sanitizeExternalUrl(href);
    if (!safeHref) return <span className="text-primary">{children}</span>;
    return (
      <a href={safeHref} className={d.a} target="_blank" rel="noopener noreferrer">
        {children}
      </a>
    );
  },
  hr: () => <hr className={d.hr} />,
  strong: ({ children }) => <strong className={d.strong}>{children}</strong>,
  img: ({ src, alt }) => {
    // A dropped image shows its alt text and never issues the request.
    if (isBlockedImageSrc(typeof src === 'string' ? src : undefined, allowLocalImages)) {
      return alt ? <span className={d.em} data-md-image-dropped="">{alt}</span> : null;
    }
    return <img src={src} alt={alt || ''} className={d.img} />;
  },
  em: ({ children }) => <em className={d.em}>{children}</em>,
  };
}

export function MarkdownRenderer({
  content,
  className,
  codeBlockActions = false,
  variant,
  onLinkClick,
  remarkPlugins: extraRemark,
  components: extraComponents,
  allowLocalImages = false,
}: MarkdownRendererProps) {
  const filtered = useMemo(() => filterMetaContent(content), [content]);
  const density = useMemo(() => markdownDensity(variant), [variant]);
  const components = useMemo(
    () => ({
      ...buildComponents(codeBlockActions, density, onLinkClick, allowLocalImages),
      ...extraComponents,
    }),
    [codeBlockActions, density, onLinkClick, allowLocalImages, extraComponents],
  );
  const remarkPlugins = useMemo<PluggableList>(
    () => (extraRemark ? [remarkGfm, ...extraRemark] : [remarkGfm]),
    [extraRemark],
  );

  // `|| undefined` keeps the no-variant, no-className case emitting a bare
  // <div> with no class attribute at all, exactly as before variants existed.
  const rootClass = [density.root, className].filter(Boolean).join(' ') || undefined;

  return (
    <div className={rootClass}>
      <ReactMarkdown
        remarkPlugins={remarkPlugins}
        rehypePlugins={[rehypeHighlight]}
        components={components}
      >
        {filtered}
      </ReactMarkdown>
    </div>
  );
}
