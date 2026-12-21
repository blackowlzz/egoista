import { useEffect, useRef } from 'react'
import { reducedMotion } from './motion'

/**
 * What the effort slider's fill shows about its level: sparks that leave the thumb and drift back
 * through the filled part, fading as they go. At the lowest level there are a few slow ones; every
 * step up makes them more, faster, bigger and brighter, so the level can be read off the motion as
 * well as the label above. `level` is 0..1; the rate eases towards it, so moving the thumb
 * quickens or calms the stream instead of switching it.
 *
 * One canvas, one animation frame at a time while the popup is open; no motion when the user asks
 * for reduced motion.
 */
type Spark = { x: number; y: number; vx: number; vy: number; age: number; life: number; size: number; warm: boolean }

const MAX = 90

export function EffortSparks({
  width,
  height,
  level,
}: {
  width: number
  height: number
  level: number
}) {
  const canvas = useRef<HTMLCanvasElement>(null)
  const goal = useRef(level)
  goal.current = level

  useEffect(() => {
    const el = canvas.current
    const ctx = el?.getContext('2d')
    if (!el || !ctx || reducedMotion()) return
    const ratio = Math.min(2, window.devicePixelRatio || 1)
    el.width = width * ratio
    el.height = height * ratio
    ctx.scale(ratio, ratio)
    const sparks: Spark[] = []
    let shown = goal.current
    let before = performance.now()
    let owed = 0
    let frame = 0
    const draw = (now: number) => {
      const dt = Math.min(0.05, (now - before) / 1000)
      before = now
      shown += (goal.current - shown) * Math.min(1, dt * 6)
      const fillWidth = el.parentElement?.offsetWidth ?? width
      const head = fillWidth - 19
      // Sparks per second: 2.5 at the lowest level, 38 at the highest.
      owed += dt * (2.5 + shown * 35.5)
      while (owed >= 1 && sparks.length < MAX && head > 14) {
        owed -= 1
        sparks.push({
          x: head + Math.random() * 3,
          y: height / 2 + (Math.random() - 0.5) * (9 + shown * 11),
          vx: -(12 + shown * 62) * (0.6 + Math.random() * 0.8),
          vy: (Math.random() - 0.5) * (6 + shown * 14),
          age: 0,
          life: 0.55 + Math.random() * 0.75,
          size: 0.8 + Math.random() * (0.9 + shown * 1.1),
          warm: Math.random() < 0.4,
        })
      }
      owed = Math.min(owed, 2)
      ctx.clearRect(0, 0, width, height)
      for (let i = sparks.length - 1; i >= 0; i--) {
        const s = sparks[i]!
        s.age += dt
        s.x += s.vx * dt
        s.y += s.vy * dt
        if (s.age >= s.life || s.x < 8) {
          sparks.splice(i, 1)
          continue
        }
        const t = s.age / s.life
        const alpha = (1 - t) ** 1.4 * (0.55 + shown * 0.4)
        // A faint streak behind the spark, in the direction it came from.
        ctx.strokeStyle = s.warm ? `rgb(255 224 170 / ${alpha * 0.45})` : `rgb(255 255 255 / ${alpha * 0.4})`
        ctx.lineWidth = s.size * 0.9
        ctx.lineCap = 'round'
        ctx.beginPath()
        ctx.moveTo(s.x, s.y)
        ctx.lineTo(s.x - s.vx * 0.045, s.y - s.vy * 0.045)
        ctx.stroke()
        ctx.fillStyle = s.warm ? `rgb(255 232 190 / ${alpha})` : `rgb(255 255 255 / ${alpha})`
        ctx.beginPath()
        ctx.arc(s.x, s.y, s.size * (1 - t * 0.5), 0, Math.PI * 2)
        ctx.fill()
      }
      frame = requestAnimationFrame(draw)
    }
    frame = requestAnimationFrame(draw)
    return () => cancelAnimationFrame(frame)
  }, [width, height])

  return (
    <canvas ref={canvas} className="nd-effort__sparks" style={{ width, height }} aria-hidden />
  )
}
