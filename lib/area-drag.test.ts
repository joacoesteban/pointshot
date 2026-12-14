import { describe, expect, it } from 'vitest'
import { AreaDrag } from './area-drag'

const VIEWPORT = { width: 1000, height: 800 }

describe('AreaDrag', () => {
  it('tracks a free-form drag from start to move', () => {
    const drag = new AreaDrag()
    expect(drag.active).toBe(false)
    drag.start({ x: 100, y: 120 })
    expect(drag.active).toBe(true)
    const rect = drag.move(
      { x: 260, y: 200 },
      VIEWPORT,
      { space: false, shift: false },
    )
    expect(rect).toEqual({ left: 100, top: 120, width: 160, height: 80 })
  })

  it('locks a 1:1 square aspect ratio while Shift is held', () => {
    const drag = new AreaDrag()
    drag.start({ x: 200, y: 200 })
    const rect = drag.move(
      { x: 350, y: 260 },
      VIEWPORT,
      { space: false, shift: true },
    )
    expect(rect).toEqual({ left: 200, top: 200, width: 150, height: 150 })

    // Releasing Shift without moving restores the rectangular span.
    const unlocked = drag.update(VIEWPORT, { space: false, shift: false })
    expect(unlocked).toEqual({ left: 200, top: 200, width: 150, height: 60 })
  })

  it('locks a square into the upper-left quadrant and clamps to viewport', () => {
    const drag = new AreaDrag()
    drag.start({ x: 50, y: 100 })
    const rect = drag.move(
      { x: 0, y: 0 },
      VIEWPORT,
      { space: false, shift: true },
    )
    expect(rect).toEqual({ left: 0, top: 50, width: 50, height: 50 })
  })

  it('repositions the marquee without changing size while Space is held', () => {
    const drag = new AreaDrag()
    drag.start({ x: 100, y: 100 })
    drag.move({ x: 250, y: 180 }, VIEWPORT, { space: false, shift: false })

    // Hold Space and drag by (+40, +30).
    const moved = drag.move(
      { x: 290, y: 210 },
      VIEWPORT,
      { space: true, shift: false },
    )
    expect(moved).toEqual({ left: 140, top: 130, width: 150, height: 80 })

    // Release Space and continue resizing smoothly from the moved anchor.
    const resized = drag.move(
      { x: 340, y: 260 },
      VIEWPORT,
      { space: false, shift: false },
    )
    expect(resized).toEqual({ left: 140, top: 130, width: 200, height: 130 })
  })

  it('clamps Space-dragged marquees within viewport edges without shrinking', () => {
    const drag = new AreaDrag()
    drag.start({ x: 800, y: 700 })
    drag.move({ x: 950, y: 780 }, VIEWPORT, { space: false, shift: false })
    const clamped = drag.move(
      { x: 1200, y: 1000 },
      VIEWPORT,
      { space: true, shift: false },
    )
    expect(clamped).toEqual({ left: 850, top: 720, width: 150, height: 80 })
  })

  it('flips badge placement vertically near top edge and horizontally near right edge', () => {
    expect(
      AreaDrag.badgePlacement(
        { left: 10, top: 50, width: 100, height: 100 },
        VIEWPORT,
      ),
    ).toEqual({ vertical: 'above', horizontal: 'left' })
    expect(
      AreaDrag.badgePlacement(
        { left: 10, top: 12, width: 100, height: 100 },
        VIEWPORT,
      ),
    ).toEqual({ vertical: 'inside', horizontal: 'left' })
    expect(
      AreaDrag.badgePlacement(
        { left: 820, top: 50, width: 100, height: 100 },
        VIEWPORT,
      ),
    ).toEqual({ vertical: 'above', horizontal: 'right' })
  })

  it('flips loupe placement away from right and bottom screen edges', () => {
    expect(AreaDrag.loupePosition({ x: 100, y: 100 }, VIEWPORT, 128, 156)).toEqual(
      { left: 124, top: 124 },
    )
    expect(AreaDrag.loupePosition({ x: 950, y: 760 }, VIEWPORT, 128, 156)).toEqual(
      { left: 798, top: 580 },
    )
  })
})
