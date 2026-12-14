<script lang="ts">
  import { invoke } from '@tauri-apps/api/core'
  import { getCurrentWebviewWindow } from '@tauri-apps/api/webviewWindow'
  import { onDestroy, tick } from 'svelte'
  import { match, P } from 'ts-pattern'
  import Symbol from '~/components/symbol.svelte'
  import { fileName, pathOf } from '~/lib/download'
  import { DEFAULT_SETTINGS, SettingsStore } from '~/lib/settings'
  import { siteOf, type Shot } from '~/lib/shot'
  import { themeController } from '~/lib/theme-controller'
  import { say } from './browser'

  type ToastShot = {
    readonly generation: number
    readonly id: string
    readonly createdAt: number
    readonly url: string
    readonly title: string
    readonly width: number
    readonly height: number
    readonly thumbnail: string
    readonly full: string
  }

  type Feedback = 'copied' | 'saved' | null

  const DRAG_THRESHOLD = 5
  const currentWindow = getCurrentWebviewWindow()

  let shot = $state.raw<ToastShot | null>(null)
  let macos = $state(false)
  let feedback = $state<Feedback>(null)
  let feedbackTimer: ReturnType<typeof setTimeout> | null = null
  let dragStart: { readonly x: number; readonly y: number } | null = null
  let dragged = false

  const clearFeedback = () => {
    if (feedbackTimer !== null) {
      clearTimeout(feedbackTimer)
      feedbackTimer = null
    }
    feedback = null
  }

  const flash = (next: Exclude<Feedback, null>) => {
    clearFeedback()
    feedback = next
    feedbackTimer = setTimeout(() => {
      feedback = null
      feedbackTimer = null
    }, 1400)
  }

  const showShot = (next: ToastShot) => {
    clearFeedback()
    dragStart = null
    dragged = false
    shot = next
    void tick().then(() => {
      void invoke('toast_ready', { generation: next.generation }).catch(
        () => undefined,
      )
    })
  }

  const asShot = ({
    id,
    createdAt,
    url,
    title,
    width,
    height,
    thumbnail,
  }: ToastShot): Shot => ({
    id,
    createdAt,
    url,
    title,
    width,
    height,
    thumbnail,
  })

  const dragNameOf = (item: ToastShot) => fileName(asShot(item), 'png')

  const subtitleOf = ({ title, url }: ToastShot) =>
    match(title.trim())
      .with(P.string.minLength(1), (value) => value)
      .otherwise(() => siteOf(url))

  const annotate = () => {
    match(shot)
      .with(P.nonNullable, ({ id }) => {
        void invoke('open_shot', { id, view: 'editor' })
        void invoke('toast_dismiss')
      })
      .otherwise(() => undefined)
  }

  const copyShot = () => {
    match(shot)
      .with(P.nonNullable, ({ id }) => {
        void invoke('toast_copy', { id })
          .then(() => {
            flash('copied')
          })
          .catch(() => undefined)
      })
      .otherwise(() => undefined)
  }

  const saveShot = () => {
    match(shot)
      .with(P.nonNullable, (item) => {
        void SettingsStore.load()
          .unwrapOr(DEFAULT_SETTINGS)
          .then(({ folder, saveAs }) =>
            invoke<boolean>('toast_save', {
              id: item.id,
              filename: pathOf(folder, dragNameOf(item)),
              saveAs,
            }),
          )
          .then((saved) => {
            if (saved) {
              flash('saved')
            }
          })
          .catch(() => undefined)
      })
      .otherwise(() => undefined)
  }

  const pinShot = () => {
    match(shot)
      .with(P.nonNullable, ({ id }) => {
        void invoke('pin_shot', { id }).catch(() => undefined)
      })
      .otherwise(() => undefined)
  }

  const triggerDrag = () => {
    match(shot)
      .with(P.nonNullable, (item) => {
        void invoke('toast_drag', {
          id: item.id,
          filename: dragNameOf(item),
        }).catch(() => undefined)
      })
      .otherwise(() => undefined)
  }

  const dismiss = () => {
    void invoke('toast_dismiss')
  }

  const setHovered = (hovered: boolean) => {
    void invoke('toast_hover', { hovered }).catch(() => undefined)
  }

  const onDragDown = ({ button, clientX, clientY }: PointerEvent) => {
    if (!macos || button !== 0) {
      return
    }
    dragStart = { x: clientX, y: clientY }
    dragged = false
  }

  const onDragMove = ({ clientX, clientY }: PointerEvent) => {
    match(dragStart)
      .with(P.nonNullable, ({ x, y }) => {
        if (Math.hypot(clientX - x, clientY - y) >= DRAG_THRESHOLD) {
          dragStart = null
          dragged = true
          triggerDrag()
          // Native NSDraggingSession consumes the mouseup before WebKit sees it.
          setTimeout(() => {
            dragged = false
          }, 250)
        }
      })
      .otherwise(() => undefined)
  }

  const onDragUp = () => {
    dragStart = null
  }

  const onThumbClick = () => {
    if (dragged) {
      dragged = false
      return
    }
    annotate()
  }

  const unlisten = currentWindow.listen<ToastShot>('toast-shot', ({ payload }) => {
    showShot(payload)
  })

  void invoke<boolean>('is_macos')
    .then((value) => {
      macos = value
    })
    .catch(() => undefined)

  void invoke<ToastShot | null>('toast_current')
    .then((current) => {
      match(current)
        .with(P.nonNullable, showShot)
        .otherwise(() => undefined)
    })
    .catch(() => undefined)

  onDestroy(() => {
    clearFeedback()
    void unlisten.then((stop) => {
      stop()
    })
  })
</script>

<div use:themeController class="shell">
  {#if shot}
    <div
      class="card bg-blur"
      role="region"
      aria-label={say('copied')}
      onpointerenter={() => {
        setHovered(true)
      }}
      onpointerleave={() => {
        setHovered(false)
      }}>
      <button
        type="button"
        class="preview"
        class:draggable={macos}
        title={say('annotate')}
        aria-label={say('annotate')}
        onpointerdown={onDragDown}
        onpointermove={onDragMove}
        onpointerup={onDragUp}
        onpointercancel={onDragUp}
        onclick={onThumbClick}>
        <img
          class="thumb"
          src={shot.thumbnail}
          alt={subtitleOf(shot)}
          draggable="false" />
      </button>

      <div class="body">
        <div class="header">
          <span class="status">
            <span class="badge-icon">
              <Symbol name="checkmark" size="12px" />
            </span>
            <span class="status-label">
              {match(feedback)
                .with('saved', () => say('saved'))
                .otherwise(() => say('copied'))}
            </span>
            <span class="dims">
              {shot.width} × {shot.height}
            </span>
          </span>
          <button
            type="button"
            class="close"
            title={say('dismiss')}
            aria-label={say('dismiss')}
            onclick={dismiss}>
            <Symbol name="xMark" size="12px" />
          </button>
        </div>

        <div class="subtitle" title={subtitleOf(shot)}>
          {subtitleOf(shot)}
        </div>

        <div class="actions">
          <button
            type="button"
            class="action"
            title={say('annotate')}
            aria-label={say('annotate')}
            onclick={annotate}>
            <Symbol name="pencil" size="14px" />
          </button>
          <button
            type="button"
            class="action"
            class:done={feedback === 'saved'}
            title={say('save')}
            aria-label={say('save')}
            onclick={saveShot}>
            <Symbol
              name={match(feedback)
                .with('saved', () => 'checkmark' as const)
                .otherwise(() => 'squareAndArrowDown' as const)}
              size="14px" />
          </button>
          <button
            type="button"
            class="action"
            class:done={feedback === 'copied'}
            title={say('copy')}
            aria-label={say('copy')}
            onclick={copyShot}>
            <Symbol
              name={match(feedback)
                .with('copied', () => 'checkmark' as const)
                .otherwise(() => 'docOnDoc' as const)}
              size="14px" />
          </button>
          <button
            type="button"
            class="action"
            title={say('pin')}
            aria-label={say('pin')}
            onclick={pinShot}>
            <Symbol name="window" size="14px" />
          </button>
          {#if macos}
            <button
              type="button"
              class="action drag-handle"
              title={say('dragFile')}
              aria-label={say('dragFile')}
              onpointerdown={onDragDown}
              onpointermove={onDragMove}
              onpointerup={onDragUp}
              onpointercancel={onDragUp}>
              <Symbol name="expand" size="14px" />
            </button>
          {:else}
            <button
              type="button"
              class="action"
              title={say('showInFolder')}
              aria-label={say('showInFolder')}
              onclick={triggerDrag}>
              <Symbol name="expand" size="14px" />
            </button>
          {/if}
        </div>
      </div>
    </div>
  {/if}
</div>

<style lang="scss">
  :global(html),
  :global(body) {
    background: transparent !important;
    margin: 0;
    padding: 0;
    overflow: hidden;
  }

  .shell {
    width: 100vw;
    height: 100vh;
    padding: 8px;
    box-sizing: border-box;
    display: flex;
    align-items: center;
    justify-content: center;
  }

  .card {
    width: 100%;
    height: 100%;
    display: flex;
    align-items: stretch;
    gap: 12px;
    padding: 10px;
    box-sizing: border-box;
    border-radius: 16px;
    background: oklch(var(--b1) / 0.94);
    border: 1px solid oklch(var(--bc) / 0.14);
    box-shadow: 0 8px 24px rgb(0 0 0 / 0.28);
    color: oklch(var(--bc));
    user-select: none;
  }

  .preview {
    flex: none;
    width: 112px;
    height: 100%;
    padding: 0;
    border: 1px solid oklch(var(--bc) / 0.12);
    border-radius: 10px;
    overflow: hidden;
    cursor: pointer;
    display: flex;
    align-items: center;
    justify-content: center;
    background: repeating-conic-gradient(
        oklch(var(--bc) / 0.08) 0% 25%,
        transparent 0% 50%
      )
      50% / 12px 12px;

    &.draggable {
      cursor: grab;
      &:active {
        cursor: grabbing;
      }
    }
    &:hover {
      border-color: oklch(var(--bc) / 0.28);
    }
  }

  .thumb {
    max-width: 100%;
    max-height: 100%;
    object-fit: contain;
    display: block;
    pointer-events: none;
  }

  .body {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    justify-content: space-between;
    gap: 4px;
  }

  .header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }

  .status {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
    font-size: 12px;
    font-weight: 600;
  }

  .badge-icon {
    width: 18px;
    height: 18px;
    border-radius: 999px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    background: hsl(150 75% 44% / 0.2);
    color: hsl(150 75% 48%);
    flex: none;
  }

  .status-label {
    white-space: nowrap;
  }

  .dims {
    opacity: 0.6;
    font-weight: 500;
    font-variant-numeric: tabular-nums;
    white-space: nowrap;
  }

  .close {
    width: 22px;
    height: 22px;
    border: none;
    border-radius: 7px;
    background: transparent;
    color: inherit;
    opacity: 0.55;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    cursor: pointer;
    flex: none;
    transition:
      opacity 0.12s linear,
      background-color 0.12s linear;

    &:hover {
      opacity: 1;
      background: oklch(var(--bc) / 0.12);
    }
  }

  .subtitle {
    font-size: 12px;
    opacity: 0.7;
    overflow: hidden;
    white-space: nowrap;
    text-overflow: ellipsis;
  }

  .actions {
    display: flex;
    align-items: center;
    gap: 6px;
  }

  .action {
    flex: 1;
    height: 30px;
    padding: 0;
    border: 1px solid oklch(var(--bc) / 0.1);
    border-radius: 8px;
    background: oklch(var(--bc) / 0.06);
    color: inherit;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    cursor: pointer;
    transition:
      background-color 0.12s linear,
      border-color 0.12s linear,
      color 0.12s linear;

    &:hover {
      background: oklch(var(--bc) / 0.14);
      border-color: oklch(var(--bc) / 0.22);
    }

    &.done {
      color: hsl(150 75% 48%);
      border-color: hsl(150 75% 48% / 0.4);
      background: hsl(150 75% 48% / 0.14);
    }

    &.drag-handle {
      cursor: grab;
      &:active {
        cursor: grabbing;
      }
    }
  }
</style>
