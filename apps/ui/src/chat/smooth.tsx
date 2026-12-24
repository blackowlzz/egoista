/**
 * TasteCode's: a text row of the chat (ChatView), what an agent writes. While it is still
 * arriving, each new word fades in (Markdown.tsx, `.yl-w`, styles/features/stream.css).
 */
import type { ChatItem } from '@yolren/contracts'
import { Markdown } from './Markdown'
import '../styles/features/stream.css'

type Said = Extract<ChatItem, { kind: 'text' }>

export function SayRow({ item, chat }: { item: Said; chat: string }) {
  const live = Boolean(item.live)
  return (
    <div className="yl-say" data-item={item.id} data-live={live || undefined}>
      <Markdown text={item.text} chat={chat} live={live} />
    </div>
  )
}
