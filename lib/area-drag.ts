import { match, P } from 'ts-pattern'
import { span, type Area, type Point } from './region'

export type Viewport = {
  readonly width: number
  readonly height: number
}

export type DragModifiers = {
  readonly space: boolean
  readonly shift: boolean
}

export type LoupeAnchor = {
  readonly left: number
  readonly top: number
}

export type BadgePlacement = {
  readonly vertical: 'above' | 'inside'
  readonly horizontal: 'left' | 'right'
}

const clamp = (value: number, min: number, max: number) =>
  Math.min(Math.max(value, min), Math.max(min, max))

const squareOf = (
  anchor: Point,
  cursor: Point,
  { width, height }: Viewport,
): Area => {
  const dx = cursor.x - anchor.x
  const dy = cursor.y - anchor.y
  const dirX = match(dx < 0)
    .with(true, () => -1)
    .with(false, () => 1)
    .exhaustive()
  const dirY = match(dy < 0)
    .with(true, () => -1)
    .with(false, () => 1)
    .exhaustive()
  const maxX = match(dirX < 0)
    .with(true, () => anchor.x)
    .with(false, () => width - anchor.x)
    .exhaustive()
  const maxY = match(dirY < 0)
    .with(true, () => anchor.y)
    .with(false, () => height - anchor.y)
    .exhaustive()
  const side = Math.min(Math.max(Math.abs(dx), Math.abs(dy)), maxX, maxY)
  return span(anchor, {
    x: anchor.x + dirX * side,
    y: anchor.y + dirY * side,
  })
}

export class AreaDrag {
  private anchor: Point | null = null
  private cursor: Point | null = null
  private lastPointer: Point | null = null
  private current: Area | null = null

  get active(): boolean {
    return this.anchor !== null
  }

  get rect(): Area | null {
    return this.current
  }

  start(point: Point): Area {
    this.anchor = point
    this.cursor = point
    this.lastPointer = point
    this.current = span(point, point)
    return this.current
  }

  move(
    point: Point,
    viewport: Viewport,
    { space, shift }: DragModifiers,
  ): Area | null {
    return match({
      anchor: this.anchor,
      cursor: this.cursor,
      last: this.lastPointer,
      current: this.current,
    })
      .with(
        {
          anchor: P.nonNullable,
          cursor: P.nonNullable,
          last: P.nonNullable,
          current: P.nonNullable,
        },
        ({ anchor, cursor, last, current }) => {
          const next = match(space)
            .with(true, () => {
              const rawDx = point.x - last.x
              const rawDy = point.y - last.y
              const left = clamp(
                current.left + rawDx,
                0,
                viewport.width - current.width,
              )
              const top = clamp(
                current.top + rawDy,
                0,
                viewport.height - current.height,
              )
              const dx = left - current.left
              const dy = top - current.top
              this.anchor = { x: anchor.x + dx, y: anchor.y + dy }
              this.cursor = { x: cursor.x + dx, y: cursor.y + dy }
              return {
                left,
                top,
                width: current.width,
                height: current.height,
              }
            })
            .with(false, () => {
              const clamped = {
                x: clamp(point.x, 0, viewport.width),
                y: clamp(point.y, 0, viewport.height),
              }
              this.cursor = clamped
              return match(shift)
                .with(true, () => squareOf(anchor, clamped, viewport))
                .with(false, () => span(anchor, clamped))
                .exhaustive()
            })
            .exhaustive()
          this.lastPointer = point
          this.current = next
          return next
        },
      )
      .otherwise(() => null)
  }

  update(viewport: Viewport, { space, shift }: DragModifiers): Area | null {
    return match({
      anchor: this.anchor,
      cursor: this.cursor,
      space,
    })
      .with({ space: true }, () => this.current)
      .with(
        { anchor: P.nonNullable, cursor: P.nonNullable },
        ({ anchor, cursor }) => {
          const next = match(shift)
            .with(true, () => squareOf(anchor, cursor, viewport))
            .with(false, () => span(anchor, cursor))
            .exhaustive()
          this.current = next
          return next
        },
      )
      .otherwise(() => null)
  }

  reset() {
    this.anchor = null
    this.cursor = null
    this.lastPointer = null
    this.current = null
  }

  static badgePlacement(
    { left, top }: Area,
    { width }: Viewport,
    badgeWidth = 260,
  ): BadgePlacement {
    const vertical = match(top < 36)
      .with(true, () => 'inside' as const)
      .with(false, () => 'above' as const)
      .exhaustive()
    const horizontal = match(left + badgeWidth > width - 8)
      .with(true, () => 'right' as const)
      .with(false, () => 'left' as const)
      .exhaustive()
    return { vertical, horizontal }
  }

  static loupePosition(
    { x, y }: Point,
    { width, height }: Viewport,
    loupeWidth: number,
    loupeHeight: number,
    offset = 24,
  ): LoupeAnchor {
    const fitsRight = x + offset + loupeWidth <= width - 8
    const fitsBottom = y + offset + loupeHeight <= height - 8
    const left = clamp(
      match(fitsRight)
        .with(true, () => x + offset)
        .with(false, () => x - offset - loupeWidth)
        .exhaustive(),
      8,
      width - loupeWidth - 8,
    )
    const top = clamp(
      match(fitsBottom)
        .with(true, () => y + offset)
        .with(false, () => y - offset - loupeHeight)
        .exhaustive(),
      8,
      height - loupeHeight - 8,
    )
    return { left, top }
  }
}
