// @vitest-environment happy-dom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import type { ChatItem } from '@yolren/contracts'
import { afterEach, beforeEach, describe, expect, it } from 'vitest'
import { SayRow } from './smooth'

// React's act() outside a test renderer.
;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true

type Said = Extract<ChatItem, { kind: 'text' }>
let root: Root
let box: HTMLDivElement

const draw = (text: string, live = true) =>
  act(() => root.render(<SayRow item={{ id: 'x1', kind: 'text', text, live } as Said} chat="c1" />))
const words = () => [...box.querySelectorAll<HTMLElement>('.yl-w')]
const delays = (selector: string) =>
  [...box.querySelectorAll<HTMLElement>(`${selector} .yl-w`)].map((word) =>
    parseInt(word.style.animationDelay, 10),
  )

beforeEach(() => {
  box = document.createElement('div')
  document.body.append(box)
  root = createRoot(box)
})

afterEach(async () => {
  await act(() => root.unmount())
  box.remove()
})

describe('a text row while its answer arrives', () => {
  it('draws a finished answer as plain text', async () => {
    await draw('All done here.', false)
    expect(words()).toHaveLength(0)
    expect(box.textContent).toBe('All done here.')
  })

  it('keeps a word’s element, and its animation, as more text comes in', async () => {
    await draw('')
    await draw('One two')
    const [first] = words()
    await draw('One two three')
    expect(words()).toHaveLength(3)
    expect(words()[0]).toBe(first)
  })

  it('times the words of every block on their own', async () => {
    await draw('')
    await draw('a b c\n\nd e f\n\n- g h\n- i j')
    const all = delays('.yl-md')
    expect(all).toHaveLength(10)
    // One wave through the whole row: no block starts again from another's timings.
    expect(all).toEqual([...all].sort((a, b) => a - b))
    expect(new Set(all).size).toBe(all.length)
  })

  it('leaves what was already long when first drawn still, and animates what follows', async () => {
    const before = 'word '.repeat(30).trim()
    await draw(before)
    expect(words().every((word) => word.classList.contains('yl-w--still'))).toBe(true)
    await draw(`${before}\n\nNew paragraph`)
    const added = words().slice(30)
    expect(added).toHaveLength(2)
    expect(added.some((word) => word.classList.contains('yl-w--still'))).toBe(false)
  })
})
