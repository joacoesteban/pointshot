<script lang="ts">
  import { invoke } from '@tauri-apps/api/core'
  import { getCurrentWebviewWindow } from '@tauri-apps/api/webviewWindow'
  import { from, fromEvent, throttle } from 'rxjs'
  import { onDestroy, tick } from 'svelte'
  import { match, P } from 'ts-pattern'
  import Outline from '~/components/outline.svelte'
  import SnagToast from '~/components/snag-toast.svelte'
  import { Chord, type Held, type SnagMode } from '~/lib/chord'
  import { DisposeBag } from '~/lib/dispose-bag'
  import type { Frame } from '~/lib/frame'
  import { t } from '~/lib/i18n'
  import type { Area } from '~/lib/region'
  import { themeController } from '~/lib/theme-controller'
  import AreaSelection from './area-selection.svelte'

  type Target = {
    readonly frame: Readonly<Record<'x' | 'y' | 'width' | 'height', number>>
    readonly label: string
  }

  // The aimed node, and the window it sits in for the Window mode, which takes the extension's page slot.
  type Aimed = Target & { readonly window: Target | null }

  type Direction = 'up' | 'down' | 'previous' | 'next'

  type Pointer = {
    readonly type: 'down' | 'move' | 'up'
    readonly x: number
    readonly y: number
    readonly button: number
  }

  type SessionPayload = {
    readonly id: number
    readonly mode: string
    readonly freezeNonce: string | null
    readonly held: Held
  }

  const MODES: readonly SnagMode[] = ['element', 'area', 'visible', 'page']

  const overlay = getCurrentWebviewWindow()
  const bag = new DisposeBag()

  const parseMode = (value: string | null): SnagMode =>
    match(value)
      .with('area', 'visible', 'page', (mode) => mode)
      .otherwise(() => 'element')

  const freezeUrlOf = (nonce: string | null): string | null =>
    match(nonce)
      .with(P.string.minLength(1), (value) => {
        const origin = match(navigator.userAgent.includes('Windows'))
          .with(true, () => 'http://shot.localhost')
          .with(false, () => 'shot://localhost')
          .exhaustive()
        return `${origin}/freeze/${encodeURIComponent(overlay.label)}?v=${encodeURIComponent(value)}`
      })
      .otherwise(() => null)

  let active = $state<boolean>(false)
  let aimed = $state.raw<Aimed | null>(null)
  let held = $state.raw<Held>(Chord.released)
  let space = $state(false)
  // A shortcut or tray item for one of the extension's other commands opens the overlay pinned to its mode.
  let pinned = $state<SnagMode>('element')
  let marquee = $state.raw<Area | null>(null)
  let frozenUrl = $state<string | null>(null)
  let frozenImage = $state<HTMLImageElement | null>(null)
  let frozenReady = $state(false)
  let width = $state(innerWidth)
  let height = $state(innerHeight)

  // On macOS the event tap sends clicks and drags, and the element pressed keeps them until the release, as pointer capture would.
  let pressed: Element | null = null
  let lastSessionId = 0
  let endedSessionId = 0

  const applySession = ({
    id,
    mode: nextMode,
    freezeNonce,
    held: initialHeld,
  }: SessionPayload) => {
    if (id <= lastSessionId || id <= endedSessionId) {
      return
    }
    lastSessionId = id
    aimed = null
    marquee = null
    pressed = null
    space = false
    pinned = parseMode(nextMode)
    held = initialHeld
    frozenReady = false
    frozenUrl = freezeUrlOf(freezeNonce)
    active = true
    // Hidden webviews suspend rAF, so acknowledge after tick() once the DOM has updated.
    void tick().then(() => {
      void invoke('overlay_ready', { id }).catch(() => undefined)
    })
  }

  const resetSession = (resetId: number) => {
    endedSessionId = Math.max(endedSessionId, lastSessionId, resetId)
    active = false
    aimed = null
    marquee = null
    pressed = null
    space = false
    held = Chord.released
    frozenReady = false
    frozenUrl = null
    // The overlay is still visible until this acknowledges, so wait a frame to paint the blank layer before hiding.
    void tick().then(() => {
      requestAnimationFrame(() => {
        void invoke('overlay_ready', { id: resetId }).catch(() => undefined)
      })
    })
  }

  const mode = $derived(
    match(Chord.mode({ held, pinned, marquee }))
      .with('element', 'area', 'visible', 'page', (mode) => mode)
      .otherwise(() => pinned),
  )

  $effect(() => {
    const inArea = active && mode === 'area'
    void invoke('set_area_mode', { active: inArea }).catch(() => undefined)
  })

  const outline = ({
    frame: { x, y, width, height },
    label,
  }: Target): Frame => {
    const bounds = { left: x, top: y, width, height }
    return { bounds, size: bounds, radius: '0', label, scope: null }
  }

  const frame = $derived(
    match({ active, mode, aimed })
      .returnType<Frame | null>()
      .with({ active: false }, () => null)
      .with({ mode: 'visible' }, ({ mode }) => {
        const bounds = { left: 0, top: 0, width, height }
        return {
          bounds,
          size: bounds,
          radius: '0',
          label: t('modeVisible'),
          scope: mode,
        }
      })
      .with({ mode: 'element', aimed: P.nonNullable }, ({ aimed }) =>
        outline(aimed),
      )
      .with(
        { mode: 'page', aimed: { window: P.nonNullable } },
        ({ aimed: { window } }) => outline(window),
      )
      .otherwise(() => null),
  )

  const send = ({ left, top, width, height }: Area) => {
    void invoke('pick', {
      frame: { x: left, y: top, width, height },
      mode,
    })
  }

  const pick = () => {
    match(frame)
      .with(P.nonNullable, ({ bounds }) => {
        send(bounds)
      })
      .otherwise(() => undefined)
  }

  const cancel = () => {
    void invoke('cancel')
  }

  const walk = (direction: Direction) => {
    void invoke('walk', { direction })
  }

  const switchMode = (next: SnagMode) => {
    if (marquee === null) {
      pinned = next
    }
  }

  const onkeydown = (event: KeyboardEvent) => {
    held = Chord.read(event)
    if (event.code === 'Space' || event.key === ' ') {
      space = true
      event.preventDefault()
      return
    }
    match(event.key)
      .with('ArrowUp', () => {
        walk('up')
      })
      .with('ArrowDown', () => {
        walk('down')
      })
      .with('ArrowLeft', () => {
        walk('previous')
      })
      .with('ArrowRight', () => {
        walk('next')
      })
      .with('1', () => {
        switchMode('element')
      })
      .with('2', () => {
        switchMode('area')
      })
      .with('3', () => {
        switchMode('visible')
      })
      .with('4', () => {
        switchMode('page')
      })
      .with('Enter', pick)
      .with('Escape', cancel)
      .otherwise(() => undefined)
  }

  const onkeyup = (event: KeyboardEvent) => {
    held = Chord.read(event)
    if (event.code === 'Space' || event.key === ' ') {
      space = false
    }
  }

  const unlisteners: Array<Promise<() => void>> = [
    overlay.listen<SessionPayload>('session', ({ payload }) => {
      applySession(payload)
    }),
    overlay.listen<number>('reset', ({ payload }) => {
      resetSession(payload)
    }),
    // Each overlay is sent its own copy of these events, converted to its display, and the global listen would also receive the other overlays' copies.
    overlay.listen<Aimed | null>('aim', ({ payload }) => {
      aimed = payload
    }),
    // macOS and Windows never give the overlay the keys, so an event tap or a keyboard hook sends them to the one that should have them.
    overlay.listen<KeyboardEventInit & { readonly type: string }>(
      'key',
      ({ payload: { type, ...init } }) => {
        dispatchEvent(new KeyboardEvent(type, init))
      },
    ),
    overlay.listen<Pointer>(
      'pointer',
      ({ payload: { type, x, y, button } }) => {
        const init = {
          bubbles: true,
          cancelable: true,
          clientX: x,
          clientY: y,
          button,
          pointerId: 1,
          isPrimary: true,
        }
        const under = match({ type, pressed })
          .with({ type: 'move', pressed: P.nonNullable }, () => null)
          .otherwise(() => document.elementFromPoint(x, y))
        const target = pressed ?? under ?? document.body
        target.dispatchEvent(new PointerEvent(`pointer${type}`, init))
        match({ type, button })
          .with({ type: 'down', button: 0 }, () => {
            target.dispatchEvent(new MouseEvent('mousedown', init))
            pressed = target
          })
          .with({ type: 'down', button: 2 }, () => {
            target.dispatchEvent(new MouseEvent('mousedown', init))
            target.dispatchEvent(new MouseEvent('contextmenu', init))
          })
          .with({ type: 'up' }, () => {
            target.dispatchEvent(new MouseEvent('mouseup', init))
            pressed = null
            match({ button, under })
              .with(
                { button: 0, under: P.when((element) => element === target) },
                () => {
                  target.dispatchEvent(new MouseEvent('click', init))
                },
              )
              .otherwise(() => undefined)
          })
          .otherwise(() => undefined)
      },
    ),
  ]

  // Pull active session state in case this overlay finished booting after Stage::open emitted "session".
  void invoke<SessionPayload | null>('overlay_state')
    .then((payload) => {
      match(payload)
        .with(P.nonNullable, applySession)
        .otherwise(() => undefined)
    })
    .catch(() => undefined)

  // The next point waits for the last hit test, so a slow tree answers the newest point instead of queueing every move.
  fromEvent<MouseEvent>(window, 'mousemove')
    .pipe(
      throttle(
        ({ clientX, clientY }) =>
          from(
            invoke('aim', { x: clientX, y: clientY }).catch(() => undefined),
          ),
        { leading: true, trailing: true },
      ),
      bag.sink(),
    )
    .subscribe()

  // With an overlay on each display, the keys follow the one under the pointer.
  fromEvent(document.documentElement, 'mouseenter')
    .pipe(bag.sink())
    .subscribe(() => {
      void invoke('focus')
    })

  fromEvent(document.documentElement, 'mouseleave')
    .pipe(bag.sink())
    .subscribe(() => {
      if (marquee === null) {
        space = false
      }
    })

  onDestroy(() => {
    bag.dispose()
    unlisteners.forEach((pending) => {
      void pending.then((unlisten) => {
        unlisten()
      })
    })
  })
</script>

<svelte:window
  bind:innerWidth={width}
  bind:innerHeight={height}
  {onkeydown}
  {onkeyup}
  onblur={() => {
    space = false
    held = Chord.released
  }}
  oncontextmenu={(event: MouseEvent) => {
    event.preventDefault()
    cancel()
  }} />

<div use:themeController>
  {#if active}
    {#if frozenUrl}
      <img
        class="frozen"
        bind:this={frozenImage}
        src={frozenUrl}
        crossorigin="anonymous"
        alt=""
        draggable="false"
        onload={() => {
          frozenReady = true
        }} />
    {/if}
    <!-- The window takes the keys, so the stage needs only the click. -->
    <!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
    <div class="stage" onclick={pick}></div>
    <Outline {frame} />
    {#if mode === 'area'}
      <AreaSelection
        {width}
        {height}
        shift={held.shift}
        {space}
        {frozenImage}
        {frozenReady}
        onpick={send}
        oncancel={cancel}
        onmarquee={(next: Area | null) => {
          marquee = next
        }} />
    {/if}
    <SnagToast
      live={{ mode, held, marquee }}
      modes={MODES}
      onpin={(mode: SnagMode) => {
        pinned = mode
      }}
      oncancel={cancel} />
  {/if}
</div>

<style lang="scss">
  :global(html),
  :global(body) {
    background: transparent !important;
  }

  /* CSS backdrop-filter cannot blur the desktop behind a transparent overlay, and flickers in macOS WebKit. */
  :global(.bg-blur),
  :global(.bg-blur\:soft) {
    backdrop-filter: none !important;
    -webkit-backdrop-filter: none !important;
  }

  .frozen {
    position: fixed;
    inset: 0;
    width: 100%;
    height: 100%;
    object-fit: fill;
    pointer-events: none;
    user-select: none;
  }

  /* macOS and Windows pass clicks through fully transparent pixels, so the stage keeps a faint shade to take them. */
  .stage {
    position: fixed;
    inset: 0;
    background-color: rgb(0 0 0 / 0.08);
    cursor: crosshair;
  }
</style>
