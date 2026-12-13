<script lang="ts">
  import { invoke } from '@tauri-apps/api/core'
  import { Result } from 'neverthrow'
  import { from, Subject, throttle } from 'rxjs'
  import { onDestroy } from 'svelte'
  import { fade } from 'svelte/transition'
  import { match, P } from 'ts-pattern'
  import { AreaDrag, type Viewport } from '~/lib/area-drag'
  import { DisposeBag } from '~/lib/dispose-bag'
  import type { Area, Point } from '~/lib/region'
  import { say } from './browser'

  type LoupePatch = {
    readonly width: number
    readonly height: number
    readonly rgba: readonly number[]
  }

  type Props = {
    readonly width: number
    readonly height: number
    readonly shift: boolean
    readonly space: boolean
    readonly frozenImage: HTMLImageElement | null
    readonly frozenReady: boolean
    readonly onpick: (rect: Area) => void
    readonly oncancel: () => void
    readonly onmarquee: (rect: Area | null) => void
  }

  const {
    width,
    height,
    shift,
    space,
    frozenImage,
    frozenReady,
    onpick,
    oncancel,
    onmarquee,
  }: Props = $props()

  // CSS pixels a drag must cover on each side, so a stray click does not snag a sliver.
  const MIN_SIDE = 4
  const SAMPLE_CELLS = 15
  const CELL_PX = 8
  const MIN_SAMPLE_MS = 60
  const LOUPE_CANVAS = SAMPLE_CELLS * CELL_PX
  const LOUPE_BOX_HEIGHT = LOUPE_CANVAS + 28

  const drag = new AreaDrag()
  const bag = new DisposeBag()
  const sampleRequests$ = new Subject<Point>()
  const offscreen = document.createElement('canvas')

  let rect = $state.raw<Area | null>(null)
  let pointer = $state.raw<Point | null>(null)
  let loupeCanvas = $state<HTMLCanvasElement | null>(null)
  let livePatch = $state.raw<LoupePatch | null>(null)
  let hex = $state<string | null>(null)

  const viewport = $derived<Viewport>({ width, height })

  const badgePlacement = $derived(
    match(rect)
      .with(P.nonNullable, (area) => AreaDrag.badgePlacement(area, viewport))
      .otherwise(() => ({
        vertical: 'above' as const,
        horizontal: 'left' as const,
      })),
  )

  const loupePosition = $derived(
    match(pointer)
      .with(P.nonNullable, (point) =>
        AreaDrag.loupePosition(point, viewport, LOUPE_CANVAS, LOUPE_BOX_HEIGHT),
      )
      .otherwise(() => null),
  )

  const hasPixels = $derived(
    (frozenReady && frozenImage !== null) || livePatch !== null,
  )

  const toHex = (value: number) => value.toString(16).padStart(2, '0')

  const drawGrid = (ctx: CanvasRenderingContext2D) => {
    ctx.strokeStyle = 'rgb(255 255 255 / 0.16)'
    ctx.lineWidth = 1
    for (let index = 1; index < SAMPLE_CELLS; index += 1) {
      const pos = index * CELL_PX + 0.5
      ctx.beginPath()
      ctx.moveTo(pos, 0)
      ctx.lineTo(pos, LOUPE_CANVAS)
      ctx.moveTo(0, pos)
      ctx.lineTo(LOUPE_CANVAS, pos)
      ctx.stroke()
    }
    const center = Math.floor(SAMPLE_CELLS / 2) * CELL_PX
    ctx.strokeStyle = '#ffffff'
    ctx.lineWidth = 1.5
    ctx.strokeRect(center + 0.75, center + 0.75, CELL_PX - 1.5, CELL_PX - 1.5)
    ctx.strokeStyle = 'rgb(0 0 0 / 0.65)'
    ctx.lineWidth = 1
    ctx.strokeRect(center - 0.5, center - 0.5, CELL_PX + 1, CELL_PX + 1)
  }

  const readCenterHex = (ctx: CanvasRenderingContext2D): string | null => {
    const center = Math.floor(SAMPLE_CELLS / 2) * CELL_PX + Math.floor(CELL_PX / 2)
    return Result.fromThrowable(() => ctx.getImageData(center, center, 1, 1))()
      .map(({ data }) => {
        const [r, g, b] = data
        return match([r, g, b])
          .with([P.number, P.number, P.number], ([red, green, blue]) =>
            `#${toHex(red)}${toHex(green)}${toHex(blue)}`.toUpperCase(),
          )
          .otherwise(() => null)
      })
      .unwrapOr(null)
  }

  const renderFromFrozen = (
    ctx: CanvasRenderingContext2D,
    image: HTMLImageElement,
    { x, y }: Point,
  ) => {
    if (width <= 0 || height <= 0 || image.naturalWidth <= 0) {
      return
    }
    const scaleX = image.naturalWidth / width
    const scaleY = image.naturalHeight / height
    const half = SAMPLE_CELLS / 2
    const sx = (x - half) * scaleX
    const sy = (y - half) * scaleY
    const sw = SAMPLE_CELLS * scaleX
    const sh = SAMPLE_CELLS * scaleY
    ctx.imageSmoothingEnabled = false
    ctx.clearRect(0, 0, LOUPE_CANVAS, LOUPE_CANVAS)
    ctx.fillStyle = '#000'
    ctx.fillRect(0, 0, LOUPE_CANVAS, LOUPE_CANVAS)
    ctx.drawImage(image, sx, sy, sw, sh, 0, 0, LOUPE_CANVAS, LOUPE_CANVAS)
    hex = readCenterHex(ctx)
    drawGrid(ctx)
  }

  const renderFromPatch = (
    ctx: CanvasRenderingContext2D,
    { width: patchWidth, height: patchHeight, rgba }: LoupePatch,
  ) => {
    if (
      patchWidth <= 0 ||
      patchHeight <= 0 ||
      rgba.length !== patchWidth * patchHeight * 4
    ) {
      return
    }
    offscreen.width = patchWidth
    offscreen.height = patchHeight
    const offCtx = offscreen.getContext('2d')
    if (offCtx === null) {
      return
    }
    const imageData = new ImageData(
      new Uint8ClampedArray(rgba),
      patchWidth,
      patchHeight,
    )
    offCtx.putImageData(imageData, 0, 0)
    ctx.imageSmoothingEnabled = false
    ctx.clearRect(0, 0, LOUPE_CANVAS, LOUPE_CANVAS)
    ctx.drawImage(
      offscreen,
      0,
      0,
      patchWidth,
      patchHeight,
      0,
      0,
      LOUPE_CANVAS,
      LOUPE_CANVAS,
    )
    hex = readCenterHex(ctx)
    drawGrid(ctx)
  }

  // Without a frozen backdrop, sample a tiny live patch on macOS at most ~16fps (ScreenCaptureKit excludes overlays).
  sampleRequests$
    .pipe(
      throttle(
        ({ x, y }) =>
          from(
            Promise.all([
              invoke<LoupePatch | null>('sample_loupe', {
                x,
                y,
                size: SAMPLE_CELLS,
              })
                .then((patch) => {
                  livePatch = patch
                })
                .catch(() => undefined),
              new Promise<void>((resolve) => {
                setTimeout(resolve, MIN_SAMPLE_MS)
              }),
            ]),
          ),
        { leading: true, trailing: true },
      ),
      bag.sink(),
    )
    .subscribe()

  $effect(() => {
    onmarquee(rect)
  })

  $effect(() => {
    const modifiers = { space, shift }
    const bounds = viewport
    if (drag.active) {
      rect = drag.update(bounds, modifiers)
    }
  })

  $effect(() => {
    const canvas = loupeCanvas
    const currentPointer = pointer
    if (
      canvas === null ||
      currentPointer === null ||
      !frozenReady ||
      frozenImage === null
    ) {
      return
    }
    const ctx = canvas.getContext('2d', { willReadFrequently: true })
    if (ctx !== null) {
      renderFromFrozen(ctx, frozenImage, currentPointer)
    }
  })

  $effect(() => {
    const canvas = loupeCanvas
    const patch = livePatch
    if (canvas === null || patch === null || (frozenReady && frozenImage !== null)) {
      return
    }
    const ctx = canvas.getContext('2d', { willReadFrequently: true })
    if (ctx !== null) {
      renderFromPatch(ctx, patch)
    }
  })

  onDestroy(() => {
    bag.dispose()
    onmarquee(null)
  })

  const pointOf = ({ clientX: x, clientY: y }: PointerEvent): Point => ({
    x,
    y,
  })

  const updatePointer = (point: Point) => {
    pointer = point
    if (!frozenReady || frozenImage === null) {
      sampleRequests$.next(point)
    }
  }

  function down(event: PointerEvent) {
    if (event.button !== 0) {
      return
    }
    const { currentTarget, pointerId } = event
    match(currentTarget)
      .with(P.instanceOf(Element), (overlay) => {
        // The desktop app on macOS dispatches synthetic pointers, which have no capture to set.
        Result.fromThrowable(() => {
          overlay.setPointerCapture(pointerId)
        })()
      })
      .otherwise(() => undefined)
    const point = pointOf(event)
    updatePointer(point)
    rect = drag.start(point)
  }

  function move(event: PointerEvent) {
    const point = pointOf(event)
    updatePointer(point)
    if (drag.active) {
      rect = drag.move(point, viewport, { space, shift })
    }
  }

  // Runs inside the pointerup dispatch, which is the user gesture the clipboard needs.
  function up(event: PointerEvent) {
    if (event.button !== 0) {
      return
    }
    match(rect)
      .with(
        { width: P.number.gte(MIN_SIDE), height: P.number.gte(MIN_SIDE) },
        (picked) => {
          drag.reset()
          onpick(picked)
        },
      )
      .otherwise(() => {
        drag.reset()
        rect = null
      })
  }
</script>

<div
  class="overlay"
  class:dim={rect === null}
  class:moving={space && rect !== null}
  data-testid="snag-selection"
  role="presentation"
  transition:fade={{ duration: 120 }}
  onpointerdown={down}
  onpointermove={move}
  onpointerup={up}
  oncontextmenu={(event) => {
    event.preventDefault()
    event.stopPropagation()
    oncancel()
  }}>
  {#if rect}
    <div
      class="marquee"
      style:left={`${String(rect.left)}px`}
      style:top={`${String(rect.top)}px`}
      style:width={`${String(rect.width)}px`}
      style:height={`${String(rect.height)}px`}>
      <span
        class="tag bg-blur bg-blur:soft bg-blur:round"
        class:inside={badgePlacement.vertical === 'inside'}
        class:right={badgePlacement.horizontal === 'right'}>
        <span class="dims">
          {Math.round(rect.width)} × {Math.round(rect.height)}
        </span>
        <span class="hint">{say('hintAreaTools')}</span>
      </span>
    </div>
  {/if}

  {#if pointer && loupePosition && hasPixels}
    <div
      class="loupe"
      style:left={`${String(loupePosition.left)}px`}
      style:top={`${String(loupePosition.top)}px`}>
      <canvas
        class="loupe-canvas"
        bind:this={loupeCanvas}
        width={LOUPE_CANVAS}
        height={LOUPE_CANVAS}></canvas>
      <div class="loupe-meta">
        <span class="coords">
          {Math.round(pointer.x)}, {Math.round(pointer.y)}
        </span>
        {#if hex}
          <span class="color">
            <span class="swatch" style:background-color={hex}></span>
            <span>{hex}</span>
          </span>
        {/if}
      </div>
    </div>
  {/if}
</div>

<style lang="scss">
  .overlay {
    position: fixed;
    inset: 0;
    cursor: crosshair;
    touch-action: none;
    user-select: none;
    transition: background-color 0.15s linear;
    &.dim {
      background: #0003;
    }
    &.moving {
      cursor: grabbing;
    }
  }

  .marquee {
    pointer-events: auto;
  }

  .tag {
    position: absolute;
    left: -1px;
    bottom: calc(100% + 8px);
    display: inline-flex;
    align-items: center;
    gap: 8px;
    padding: 4px 10px;
    font-size: 12px;
    white-space: nowrap;
    pointer-events: none;

    &.inside {
      top: 8px;
      left: 8px;
      bottom: auto;
    }

    &.right {
      left: auto;
      right: -1px;
    }

    &.inside.right {
      left: auto;
      right: 8px;
    }
  }

  .dims {
    font-weight: 700;
    font-variant-numeric: tabular-nums;
  }

  .hint {
    opacity: 0.72;
    font-size: 11px;
  }

  .loupe {
    position: fixed;
    z-index: 9998;
    pointer-events: none;
    border-radius: 12px;
    overflow: hidden;
    background: rgb(18 18 22 / 0.92);
    border: 1px solid rgb(255 255 255 / 0.22);
    box-shadow: 0 10px 28px rgb(0 0 0 / 0.45);
  }

  .loupe-canvas {
    display: block;
    image-rendering: pixelated;
  }

  .loupe-meta {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 6px;
    height: 28px;
    padding: 0 8px;
    font-size: 11px;
    font-weight: 600;
    font-variant-numeric: tabular-nums;
    color: #fff;
    background: rgb(12 12 16 / 0.96);
    border-top: 1px solid rgb(255 255 255 / 0.12);
  }

  .color {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    opacity: 0.9;
  }

  .swatch {
    width: 9px;
    height: 9px;
    border-radius: 2px;
    border: 1px solid rgb(255 255 255 / 0.35);
    flex: none;
  }
</style>
