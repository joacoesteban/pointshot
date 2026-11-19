<script lang="ts">
  import { invoke } from '@tauri-apps/api/core'
  import { emitTo } from '@tauri-apps/api/event'
  import { getCurrentWindow, LogicalSize } from '@tauri-apps/api/window'
  import { concatMap, filter, first, fromEvent, Observable, share } from 'rxjs'
  import Filters from '~/components/filters.svelte'
  import Popup from '~/components/popup.svelte'
  import Toaster from '~/components/toaster.svelte'
  import { DisposeBag } from '~/lib/dispose-bag'
  import { INTERACTIVE } from '~/lib/draggable'
  import { Failure } from '~/lib/failure'
  import { t } from '~/lib/i18n'
  import { DEFAULT_SETTINGS, SettingsStore } from '~/lib/settings'
  import type { Shot } from '~/lib/shot'
  import { ShotActions } from '~/lib/shot-actions'
  import { ShotLibrary } from '~/lib/shot-library'
  import { ShotViewer } from '~/lib/shot-viewer'
  import { themeController } from '~/lib/theme-controller'
  import type { OptionsView } from '~/messages'
  import { match, P } from 'ts-pattern'

  // The extension's popup keeps within 85% of the page; this one within 85% of the display.
  const CAP = Math.round(screen.availHeight * 0.85)

  const popup = getCurrentWindow()
  const library = new ShotLibrary()
  const actions = new ShotActions(library, document.body)
  const shots$ = library.shots$
  const removed$ = library.removed$

  let settings = $state(DEFAULT_SETTINGS)
  let shown = $state<readonly Shot[]>([])

  SettingsStore.changes().subscribe((next) => {
    settings = next
  })

  const remove = (shots: readonly Shot[]) => {
    library.remove(shots)
  }

  const viewer = new ShotViewer(
    library,
    actions,
    () => settings,
    () => shown,
    remove,
  )

  void library.refresh().mapErr(Failure.report)
  library.failures$.subscribe((error) => {
    Failure.report(error, t('couldNotDelete'))
  })

  // The window moves instead of the popup inside it. Caught before the popup's own drag sees the press, which would leave its cursor grabbing, since the window takes the moves that follow.
  fromEvent<PointerEvent>(window, 'pointerdown', { capture: true })
    .pipe(
      filter(
        ({ target, button }) =>
          button === 0 &&
          !(target instanceof Element && target.closest(INTERACTIVE)),
      ),
    )
    .subscribe((event) => {
      event.stopPropagation()
      void popup.startDragging()
    })

  const follow = (wrapper: HTMLElement) => {
    const { sink, dispose } = new DisposeBag()
    const fitted$ = new Observable<void>((subscriber) => {
      const observer = new ResizeObserver(() => {
        subscriber.next()
      })
      observer.observe(wrapper)
      return () => {
        observer.disconnect()
      }
    }).pipe(
      concatMap(() =>
        popup.setSize(
          new LogicalSize(wrapper.offsetWidth, wrapper.offsetHeight),
        ),
      ),
      share(),
      sink(),
    )
    fitted$.pipe(first()).subscribe(() => {
      void popup.show().then(() => popup.setFocus())
    })
    fitted$.subscribe()
    return { destroy: dispose }
  }

  // The window takes the popup's size, and shows once it has it.
  const fit = (node: HTMLElement) =>
    match(node.querySelector<HTMLElement>('.popup-wrapper'))
      .with(P.nonNullable, follow)
      .otherwise(() => undefined)
</script>

<div use:themeController use:fit style:--popup-cap="{CAP}px">
  <Popup
    visible
    ghost={false}
    shots={$shots$}
    removed={$removed$}
    placement={{ position: { x: 0, y: 0 }, onrest: () => undefined }}
    onclose={() => {
      void popup.hide()
    }}
    onpick={() => {
      void invoke('capture', { mode: 'element' })
    }}
    onopen={(shot: Shot) => {
      void emitTo('main', 'open', shot)
    }}
    oncopy={(shot: Shot) => {
      viewer.copy(shot)
    }}
    onremove={remove}
    onshown={(next: readonly Shot[]) => {
      shown = next
    }}
    onundo={() => {
      library.undo()
    }}
    onoptions={(view: OptionsView) => {
      void emitTo('main', 'options', view)
    }} />
  <Toaster />
  <Filters />
</div>

<style lang="scss">
  :global(html),
  :global(body) {
    background: transparent !important;
  }
  :global(.popup-wrapper .popup-container) {
    max-height: var(--popup-cap);
  }
</style>
