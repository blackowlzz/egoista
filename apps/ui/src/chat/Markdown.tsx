/**
 * What an agent writes, drawn: Markdown, read by hand into React elements (nothing an agent
 * writes is set as HTML, so nothing it writes can run; a formula is KaTeX's own markup, with
 * trust off: MathFormula.tsx). Written for text that's still arriving:
 * a code block not yet closed is drawn as one, and a block that hasn't changed isn't drawn
 * again as more text comes in under it.
 *
 * It reads what agents actually write: paragraphs (a line break stays a line break),
 * headings, lists (nested, numbered, task boxes), fenced code with a Copy button, quotes,
 * tables, rules, formulas (`$$…$$`, `\[…\]`); and in a line: code, bold, italic,
 * strikethrough, links and formulas (`\(…\)`, `$…$`; math.ts says what counts). A web link
 * opens in the app's browser (Ctrl/⌘+click: your own); a file the chat's folder has, named
 * in code, a link or the text, opens in the panel's Files once the reply has settled
 * (features/links). It never takes the window anywhere. Styles: chat.css.
 */
import { createContext, memo, useContext, useEffect, useRef, type ReactNode } from 'react'
import {
  FileLink,
  FilesRoot,
  proseFiles,
  useSettledReply,
  WebLink,
} from '../features/links/ChatLinks'
import { parseFileRef, webLinkKind } from '../features/links/refs'
import { CodeBlock } from './CodeBlock'
import {
  displayMathAt,
  DISPLAY_OPEN,
  INLINE_MATH,
  isBracketFormula,
  isDollarFormula,
  mayHaveMath,
  openDisplay,
} from './math'
import { loadMath, MathFormula } from './MathFormula'
import { PictureChat, ReplyPictures } from './ReplyPicture'
import { Visual } from './Visual'

type Item = { blocks: Block[]; task: boolean | null }

type Block =
  | { kind: 'p'; text: string }
  | { kind: 'h'; level: number; text: string }
  | { kind: 'code'; lang: string; text: string; closed: boolean }
  | { kind: 'quote'; blocks: Block[] }
  | { kind: 'list'; ordered: boolean; start: number; items: Item[] }
  | { kind: 'table'; head: string[]; rows: string[][] }
  | { kind: 'hr' }
  | { kind: 'math'; tex: string; source: string }

const FENCE = /^(\s*)(`{3,}|~{3,})\s*([\w+#.-]*)\s*$/
const HEADING = /^\s{0,3}(#{1,6})\s+(.*?)\s*#*\s*$/
const RULE = /^\s{0,3}([-*_])(\s*\1){2,}\s*$/
const BULLET = /^(\s*)([-*+]|\d{1,9}[.)])\s+(.*)$/
const TASK = /^\[([ xX])\]\s+/
const DIVIDER = /^\s*\|?\s*:?-{2,}:?\s*(\|\s*:?-{2,}:?\s*)*\|?\s*$/

const cells = (line: string) =>
  line
    .trim()
    .replace(/^\||\|$/g, '')
    .split(/(?<!\\)\|/)
    .map((cell) => cell.trim().replaceAll('\\|', '|'))

function parse(source: string): Block[] {
  const lines = source.replace(/\r\n?/g, '\n').split('\n')
  const blocks: Block[] = []
  let at = 0
  while (at < lines.length) {
    const line = lines[at]!
    if (!line.trim()) {
      at++
      continue
    }
    const fence = FENCE.exec(line)
    if (fence) {
      const [, indent = '', mark = '', lang = ''] = fence
      const body: string[] = []
      at++
      while (
        at < lines.length &&
        !new RegExp(`^\\s*${mark[0]}{${mark.length},}\\s*$`).test(lines[at]!)
      )
        body.push(lines[at++]!.replace(new RegExp(`^\\s{0,${indent.length}}`), ''))
      const closed = at < lines.length
      at++
      blocks.push({ kind: 'code', lang, text: body.join('\n'), closed })
      continue
    }
    const math = displayMathAt(lines, at)
    if (math) {
      blocks.push({ kind: 'math', tex: math.tex, source: math.source })
      at = math.end
      continue
    }
    const heading = HEADING.exec(line)
    if (heading) {
      blocks.push({ kind: 'h', level: heading[1]!.length, text: heading[2]! })
      at++
      continue
    }
    if (RULE.test(line)) {
      blocks.push({ kind: 'hr' })
      at++
      continue
    }
    if (/^\s{0,3}>/.test(line)) {
      const body: string[] = []
      while (at < lines.length && /^\s{0,3}>/.test(lines[at]!))
        body.push(lines[at++]!.replace(/^\s{0,3}>\s?/, ''))
      blocks.push({ kind: 'quote', blocks: parse(body.join('\n')) })
      continue
    }
    if (line.includes('|') && DIVIDER.test(lines[at + 1] ?? '')) {
      const head = cells(line)
      const rows: string[][] = []
      at += 2
      while (at < lines.length && lines[at]!.includes('|') && lines[at]!.trim())
        rows.push(cells(lines[at++]!))
      blocks.push({ kind: 'table', head, rows })
      continue
    }
    const bullet = BULLET.exec(line)
    if (bullet) {
      const indent = bullet[1]!.length
      const ordered = /\d/.test(bullet[2]!)
      const items: Item[] = []
      while (at < lines.length) {
        const first = BULLET.exec(lines[at]!)
        if (!first || first[1]!.length !== indent || /\d/.test(first[2]!) !== ordered) break
        const inset = indent + first[2]!.length + 1
        let words = first[3]!
        const task = TASK.exec(words)
        if (task) words = words.slice(task[0].length)
        const body = [words]
        at++
        while (at < lines.length) {
          const next = lines[at]!
          const blank = !next.trim()
          const deeper = next.search(/\S/) > indent
          if (blank) {
            const after = lines.slice(at + 1).find((one) => one.trim())
            if (after === undefined || after.search(/\S/) <= indent) break
          } else if (!deeper) break
          body.push(next.slice(Math.min(inset, Math.max(0, next.search(/\S/)))))
          at++
        }
        items.push({ blocks: parse(body.join('\n')), task: task ? task[1] !== ' ' : null })
      }
      blocks.push({ kind: 'list', ordered, start: parseInt(bullet[2]!, 10) || 1, items })
      continue
    }
    const body = [line]
    at++
    while (at < lines.length) {
      const next = lines[at]!
      if (!next.trim() || FENCE.test(next) || HEADING.test(next) || RULE.test(next)) break
      if (/^\s{0,3}>/.test(next) || BULLET.test(next)) break
      if (DISPLAY_OPEN.test(next) && displayMathAt(lines, at)) break
      body.push(next)
      at++
    }
    blocks.push({ kind: 'p', text: body.join('\n') })
  }
  return blocks
}

/** Code spans first (no formula starts inside one), then formulas (math.ts), links, emphasis
    and escapes (`\$` is a dollar). */
const INLINE = new RegExp(
  [
    /(`+)([\s\S]+?)\1/.source,
    INLINE_MATH,
    /\[([^\]\n]+)\]\(([^)\s]+)(?:\s+"[^"]*")?\)|(https?:\/\/[^\s<>]+)|\*\*(\S[\s\S]*?)\*\*|__(\S[\s\S]*?)__|~~(\S[\s\S]*?)~~|\*([^\s*][\s\S]*?)\*|(?<!\w)_([^\s_][\s\S]*?)_(?!\w)|\\([\\`*_{}[\]()#+\-.!~|>$])/
      .source,
  ].join('|'),
  'g',
)

/** What a Markdown that is still arriving shares among its words (`.yl-w`, styles/features/
    stream.css): when each word starts and how long it animates (kept across renders, so a
    running animation is never retimed; `delay` -1 is a word that does not animate), the time the
    next new word may start, and the recent spacing between word starts. Null once the Markdown
    is finished: plain text then. */
type Timing = { delay: number; duration: number; glow: boolean; born: number }
type Stagger = {
  words: Map<string, Timing>
  next: number
  lastStart: number
  spacing: number
  silent: boolean
}
const WordFade = createContext<Stagger | null>(null)
/** Set by `BlockView` for the `inline` calls it makes (they run inside its render). */
let fadeWords: Stagger | null = null

/** New words start one after another, this far apart, so text arriving in bursts still runs
    along as a wave. When more are waiting than this much time (`LAG_MS`) allows, the gap closes
    up (down to `GAP_MIN_MS`). */
const GAP_MS = 30
const GAP_MIN_MS = 5
const LAG_MS = 600
const LAG_MAX_MS = 1500
/** The effect spans about this many words however fast the text comes (its duration is that
    many word spacings, within the limits), so it stays on the line being written instead of
    spreading over several when the text runs fast. */
const TAIL_WORDS = 5
const DURATION_MIN_MS = 130
const DURATION_MAX_MS = 420
/** Only the last words of what is being written glow and blur (the edge); a new word further
    back, in a burst, only fades in quickly, closer together. */
const GLOW_WORDS = 5
const SOFT_GAP_MS = 12
const SOFT_MS = 160
/** Text already this long when the Markdown first draws (a chat opened mid-answer) is shown as
    it is; only text that arrives afterwards animates. */
const SETTLED_WORDS = 24

function timingFor(stagger: Stagger, glow: boolean): Timing {
  if (stagger.silent) return { delay: -1, duration: 0, glow, born: 0 }
  const now = performance.now()
  const lag = Math.max(0, stagger.next - now)
  const base = glow ? GAP_MS : SOFT_GAP_MS
  const gap = lag > LAG_MS ? Math.max(GAP_MIN_MS, (base * LAG_MS) / lag) : base
  const delay = Math.round(Math.min(lag, LAG_MAX_MS))
  if (!glow) {
    stagger.next = Math.max(stagger.next, now) + gap
    return { delay, duration: SOFT_MS, glow, born: now }
  }
  const start = now + delay
  const sample = Math.min(Math.max(start - stagger.lastStart, GAP_MIN_MS), 200)
  stagger.spacing = stagger.spacing * 0.7 + sample * 0.3
  stagger.lastStart = start
  stagger.next = Math.max(stagger.next, now) + gap
  const duration = Math.round(
    Math.min(
      Math.max(TAIL_WORDS * Math.min(stagger.spacing, sample), DURATION_MIN_MS),
      DURATION_MAX_MS,
    ),
  )
  return { delay, duration, glow, born: now }
}

/** A run of plain text with each word in its own element, keyed by its place: a word already
    there keeps its element (and its finished animation), a new word is a new element and
    animates in. */
function fadingWords(piece: string, key: string, stagger: Stagger): ReactNode[] {
  const parts = piece.split(/(\s+)/)
  const total = parts.filter((part) => part !== '' && !/^\s+$/.test(part)).length
  let seen = 0
  return parts.map((part, i) => {
    if (part === '' || /^\s+$/.test(part)) return part
    const at = `${key}.${i}`
    const after = total - 1 - seen++
    let timing = stagger.words.get(at)
    if (timing === undefined) {
      timing = timingFor(stagger, after < GLOW_WORDS)
      stagger.words.set(at, timing)
    } else if (timing.glow && timing.delay > 0 && after >= GLOW_WORDS) {
      // Still waiting its turn, and the text has moved on past it: it is no longer the edge, so
      // it fades in quickly now instead of glowing late.
      const now = performance.now()
      if (now < timing.born + timing.delay) {
        timing = { delay: 0, duration: SOFT_MS, glow: false, born: now }
        stagger.words.set(at, timing)
      }
    }
    return (
      <span
        key={at}
        className={timing.delay < 0 ? 'yl-w yl-w--still' : timing.glow ? 'yl-w' : 'yl-w yl-w--soft'}
        style={
          timing.delay < 0
            ? undefined
            : { animationDuration: `${timing.duration}ms`, animationDelay: `${timing.delay}ms` }
        }
      >
        {part}
      </span>
    )
  })
}

/** `key`: where this text is, to start its React keys with. `root`: the chat's folder, once the
    text has settled: files it names become links. */
function inline(text: string, key: string, root: string | null = null): ReactNode[] {
  const out: ReactNode[] = []
  let last = 0
  const words = (piece: string, at: number) =>
    fadeWords
      ? out.push(...fadingWords(piece, `${key}${at}`, fadeWords))
      : root
        ? out.push(...proseFiles(piece, root, `${key}${at}`))
        : out.push(piece)
  for (const match of text.matchAll(INLINE)) {
    const at = match.index
    if (at > last) words(text.slice(last, at), last)
    const [whole, , code, twin, bracket, paren, dollar] = match
    const [label, url, bare, bold, bold2, strike, em, em2, escaped] = match.slice(7)
    const k = `${key}${at}`
    if (twin !== undefined || paren !== undefined)
      out.push(<MathFormula key={k} tex={(twin ?? paren)!.trim()} source={whole} display={false} />)
    else if (bracket !== undefined) {
      if (isBracketFormula(bracket))
        out.push(<MathFormula key={k} tex={bracket.trim()} source={whole} display />)
      else out.push('[', ...inline(bracket, `${k}.`, root), ']')
    } else if (dollar !== undefined) {
      if (isDollarFormula(dollar))
        out.push(<MathFormula key={k} tex={dollar} source={whole} display={false} />)
      else words(whole, at)
    } else if (code !== undefined) {
      const shown = code.trim() || code
      const file = root ? parseFileRef(shown) : null
      out.push(
        root && file ? (
          <FileLink key={k} root={root} file={file}>
            <code>{shown}</code>
          </FileLink>
        ) : (
          <code key={k}>{shown}</code>
        ),
      )
    } else if (label !== undefined && url !== undefined) {
      const file = root && !webLinkKind(url) ? parseFileRef(url, true) : null
      out.push(
        root && file ? (
          <FileLink key={k} root={root} file={file}>
            {inline(label, `${k}.`)}
          </FileLink>
        ) : (
          <WebLink key={k} url={url}>
            {inline(label, `${k}.`)}
          </WebLink>
        ),
      )
    } else if (bare !== undefined) {
      // An address ends before the punctuation that follows it.
      const address = bare.replace(/[.,;:!?)\]}'"]+$/, '')
      out.push(
        <WebLink key={k} url={address}>
          {address}
        </WebLink>,
      )
      if (address.length < bare.length) out.push(bare.slice(address.length))
    } else if (bold !== undefined || bold2 !== undefined)
      out.push(<strong key={k}>{inline(bold ?? bold2!, `${k}.`, root)}</strong>)
    else if (strike !== undefined) out.push(<s key={k}>{inline(strike, `${k}.`, root)}</s>)
    else if (em !== undefined || em2 !== undefined)
      out.push(<em key={k}>{inline(em ?? em2!, `${k}.`, root)}</em>)
    else if (escaped !== undefined) out.push(escaped)
    last = at + whole.length
  }
  if (last < text.length) words(text.slice(last), last)
  return out
}

/** `at`: the block's place in the Markdown (`2/0/`). It starts the key of every word in it, so
    no two blocks share a word's timing (`Stagger.words`). */
function BlockView({ block, at }: { block: Block; at: string }): ReactNode {
  const root = useContext(FilesRoot)
  fadeWords = useContext(WordFade)
  switch (block.kind) {
    case 'p':
      return (
        <ReplyPictures text={block.text}>
          <p>{inline(block.text, at, root)}</p>
        </ReplyPictures>
      )
    case 'h': {
      const Tag = `h${Math.min(block.level + 1, 6)}` as 'h2'
      return <Tag data-level={block.level}>{inline(block.text, at, root)}</Tag>
    }
    case 'code':
      if (block.lang === 'visual') return <Visual source={block.text} open={!block.closed} />
      return <CodeBlock lang={block.lang} text={block.text} closed={block.closed} />
    case 'quote':
      return (
        <blockquote>
          <Blocks blocks={block.blocks} at={at} />
        </blockquote>
      )
    case 'hr':
      return <hr />
    case 'math':
      return (
        <div className="yl-md__math">
          <MathFormula tex={block.tex} source={block.source} display />
        </div>
      )
    case 'list': {
      const Tag = block.ordered ? 'ol' : 'ul'
      return (
        <Tag {...(block.ordered && block.start !== 1 ? { start: block.start } : {})}>
          {block.items.map((item, i) => (
            <li key={i} data-task={item.task === null ? undefined : item.task ? 'done' : 'open'}>
              {item.task !== null && <span className="yl-md__box" aria-hidden />}
              <Blocks blocks={item.blocks} at={`${at}${i}/`} />
            </li>
          ))}
        </Tag>
      )
    }
    case 'table':
      return (
        <div className="yl-md__table">
          <table>
            <thead>
              <tr>
                {block.head.map((cell, i) => (
                  <th key={i}>{inline(cell, `${at}h${i}/`, root)}</th>
                ))}
              </tr>
            </thead>
            <tbody>
              {block.rows.map((row, r) => (
                <tr key={r}>
                  {block.head.map((_, c) => (
                    <td key={c}>{inline(row[c] ?? '', `${at}${r}-${c}/`, root)}</td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )
  }
}

function Blocks({ blocks, at }: { blocks: Block[]; at: string }) {
  return blocks.map((block, i) => <BlockView key={i} block={block} at={`${at}${i}/`} />)
}

// Memoised: a chunk whose source is unchanged is not parsed or drawn again as more text arrives.
const Chunk = memo(function Chunk({ source, at }: { source: string; at: string }) {
  // KaTeX starts loading as soon as a formula may be coming, so it has usually arrived by the
  // time the formula closes and draws once.
  const math = mayHaveMath(source)
  useEffect(() => {
    if (math) void loadMath()
  }, [math])
  return <Blocks blocks={parse(source)} at={at} />
})

function chunks(text: string): string[] {
  const out: string[] = []
  let piece: string[] = []
  let fence: string | null = null
  /** The close of a display formula still open: it stays one chunk across blank lines. */
  let math: string | null = null
  let blank = false
  const lines = text.replace(/\r\n?/g, '\n').split('\n')
  for (const line of lines) {
    const mark = FENCE.exec(line)?.[2]
    if (fence) {
      if (mark && mark[0] === fence[0] && mark.length >= fence.length) fence = null
    } else if (math) {
      if (mark) {
        math = null
        fence = mark
      } else if (line.includes(math)) math = null
    } else if (mark) fence = mark
    else if ((math = openDisplay(line))) {
      if (blank && !/^\s/.test(line)) {
        out.push(piece.join('\n'))
        piece = []
      }
    } else if (!line.trim()) {
      blank = piece.length > 0
      if (blank) piece.push(line)
      continue
    } else if (blank && !/^\s/.test(line) && !BULLET.test(line) && !/^\s{0,3}>/.test(line)) {
      out.push(piece.join('\n'))
      piece = []
    }
    blank = false
    piece.push(line)
  }
  if (piece.length) out.push(piece.join('\n'))
  return out
}

/** `chat`: the chat it's in, where its pictures are read from (ReplyPicture.tsx). `live`:
    still streaming, so the files it names aren't looked at yet. */
export function Markdown({ text, chat, live }: { text: string; chat?: string; live?: boolean }) {
  const folder = useContext(FilesRoot)
  const stagger = useRef<Stagger | null>(null)
  // Text that is already long when it is first drawn is not animated (see SETTLED_WORDS).
  stagger.current ??= {
    words: new Map(),
    next: 0,
    lastStart: 0,
    spacing: 40,
    silent: text.split(/\s+/).length > SETTLED_WORDS,
  }
  useEffect(() => {
    if (stagger.current) stagger.current.silent = false
  }, [])
  useSettledReply(!!live, folder)
  return (
    <PictureChat value={chat}>
      <FilesRoot value={live ? null : folder}>
        <WordFade.Provider value={live ? stagger.current : null}>
          <div className="yl-md">
            {chunks(text).map((source, i) => (
              <Chunk key={i} at={`${i}/`} source={source} />
            ))}
          </div>
        </WordFade.Provider>
      </FilesRoot>
    </PictureChat>
  )
}
