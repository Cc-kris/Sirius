import { Target, Power } from "@phosphor-icons/react";
import { open as openFileDialog } from "@tauri-apps/plugin-dialog";
import {
  forwardRef,
  useCallback,
  useEffect,
  useId,
  useImperativeHandle,
  useMemo,
  useRef,
  useState,
} from "react";

import { ComposerActionSlot } from "@/components/conversation/ComposerActionSlot";
import { ComposerAddMenu } from "@/components/conversation/ComposerAddMenu";
import { ComposerDropOverlay } from "@/components/conversation/ComposerDropOverlay";
import { ComposerFooterHint } from "@/components/conversation/ComposerFooterHint";
import { ComposerGoalControls } from "@/components/conversation/ComposerGoalControls";
import { ComposerModeMenu } from "@/components/conversation/ComposerModeMenu";
import { ComposerSlashMenu } from "@/components/conversation/ComposerSlashMenu";
import {
  applyCommandFill,
  filterCommands,
  getSlashCommands,
  menuKeyAction,
  shouldShowSlashMenu,
  slashTokenAt,
} from "@/lib/slash-commands";
import { serializeModeInvocation, type ModeId } from "@/lib/modes";
import { ComposerModeEyebrow } from "@/components/conversation/ComposerModeEyebrow";
import {
  composeModeInvocationArg,
  type ModeParams,
} from "@/components/conversation/composer-mode-model";
import { ComposerImageStrip } from "@/components/conversation/ComposerImageStrip";
import { ComposerQueueStrip } from "@/components/conversation/ComposerQueueStrip";
import { ImagePreviewDialog } from "@/components/conversation/ImagePreviewDialog";
import { ConfirmActionDialog } from "@/components/ui/confirm-action-dialog";
import {
  EffortPill,
  type ComposerReasoningEffortState,
} from "@/components/conversation/EffortPill";
import {
  LLMPill,
  type ComposerLLMOption,
} from "@/components/conversation/LLMPill";
import { SavedPromptDialogs } from "@/components/conversation/SavedPromptDialogs";
import { COMPOSER_MAX_HEIGHT_PX } from "@/components/conversation/composer-styles";
import { TooltipLabel } from "@/components/ui/tooltip";
import { useComposerFocus } from "@/hooks/useComposerFocus";
import { useComposerGoal } from "@/hooks/useComposerGoal";
import { useFileReferences } from "@/hooks/useFileReferences";
import { useImageAttachments } from "@/hooks/useImageAttachments";
import { usePasteFold } from "@/hooks/usePasteFold";
import type { ImageBlockReason } from "@/lib/composer-images";
import {
  dropComposerDraft,
  readComposerDraft,
  saveComposerDraft,
} from "@/lib/composer-draft";
import { useCopy } from "@/lib/i18n";
import { goalPillLabel } from "@/lib/goals";
import {
  readBindings,
  runningBoundInstances,
} from "@/lib/hive-binding";
import {
  listHiveInstances,
  stopHiveInstance,
  type HiveInstance,
} from "@/lib/hive-board";
import { isImeCompositionKeydown } from "@/lib/ime";
import { findPromptFillSlot } from "@/lib/saved-prompts";
import { isSideQuestion } from "@/lib/side-question";
import { cn } from "@/lib/utils";
import { useQueueStore } from "@/stores/queue";
import { useSessionsStore } from "@/stores/sessions";
import { useUiStore } from "@/stores/ui";
import { makeAppError } from "@/types/app-error";
import type { GoalBrief } from "@/types/goal";

import type {
  ComposerHandle,
  ComposerProps,
} from "@/components/conversation/composer-props";

export type { ComposerLLMOption };
export type { ComposerReasoningEffortState };

// Re-exported so callers wiring `onImageBlocked` keep importing the
// block-reason contract from the Composer; the type itself now lives with
// the image helpers in `@/lib/composer-images`.
export type { ImageBlockReason };

// The public prop / handle contracts live in composer-props.ts; re-exported
// here so callers keep importing them from the Composer.
export type { ComposerHandle, ComposerProps };

/**
 * Composer — text input + LLM switcher + submit/stop. Per DESIGN.md §4.4.
 *
 * Apricot focus ring is the brand moment; submit button is the only
 * place we use apricot as a CTA fill. When the agent is running,
 * stopMode replaces submit with a deep-amber Stop button at the same
 * position.
 */
export const Composer = forwardRef<ComposerHandle, ComposerProps>(
  function Composer(
    {
      llmDisplayName,
      value,
      onChange,
      onSubmit,
      stopMode = false,
      gaRuntimeReady = false,
      isStopping = false,
      onStop,
      submitAckTick = 0,
      disabled = false,
      placeholder,
      ghostSuggestion,
      draftKey,
      llms,
      onSelectLLM,
      llmConfigHint,
      onConfigureModels,
      requiresModelConfig = false,
      onOpenLLMSwitcher,
      reasoningEffort,
      goal,
      hasActiveGoal = false,
      onGoalSubmit,
      showFooterHint = false,
      staticHint,
      imagesEnabled = true,
      onImageBlocked,
      onTextDropBlocked,
    },
    ref,
  ) {
    const copy = useCopy();
    // Hybrid controlled / uncontrolled. When `value` prop is provided
    // we render it directly; otherwise we maintain an internal copy.
    // Avoid syncing prop -> internal in an effect (React 19 / Compiler
    // flags that as cascading-render-prone) — derive on render instead.
    // Uncontrolled state seeds from the parked draft (if any) — the
    // Composer is keyed per session, so a switch-back remounts here.
    // Snapshot once on mount; the parking lot is not reactive.
    const [initialDraft] = useState(() =>
      draftKey && value === undefined ? readComposerDraft(draftKey) : undefined,
    );
    const [internal, setInternal] = useState(initialDraft?.text ?? "");
    const isControlled = value !== undefined;
    const text = isControlled ? value : internal;
    const textareaRef = useRef<HTMLTextAreaElement>(null);
    // Slash completion. The open flag, the token being edited and the
    // highlighted row all live here because the composer owns the caret;
    // the menu component is a pure list (see ComposerSlashMenu).
    const [slashOpen, setSlashOpen] = useState(false);
    const [slashQuery, setSlashQuery] = useState("");
    const [slashStart, setSlashStart] = useState(0);
    const [slashIndex, setSlashIndex] = useState(0);
    // IME composition must not pop the menu: the candidate window's Enter
    // and arrows belong to the input method, not to us (card §1.5).
    const composingRef = useRef(false);
    const composerRootRef = useRef<HTMLDivElement>(null);
    // Screen-reader bridge for the ghost suggestion: the overlay is
    // aria-hidden (visual duplicate of what aria-describedby carries),
    // so AT users hear the suggestion via this sr-only description on
    // the textarea instead.
    const ghostDescId = useId();

    // File references ([File #N: name] placeholders for dropped / picked
    // non-image paths, expanded to absolute paths at submit). Declared
    // before the image hook because the drop intake below routes its
    // non-image subset here.
    const {
      insertPathReferences,
      expandFileRefPlaceholders,
      resetFileRefRegistry,
    } = useFileReferences({
      text,
      textareaRef,
      applyValue: (next) => {
        setInternal(next);
        onChange?.(next);
      },
    });

    // Image attachments (pending tiles, hidden file input, preview dialog,
    // and the paste / drop / picker intake) live in their own hook so the
    // object-URL lifetime bookkeeping doesn't tangle with the textarea.
    const {
      pendingImages,
      hasPendingImages,
      previewImages,
      previewIndex,
      setPreviewIndex,
      isDropActive,
      acceptPickedPaths,
      tryAcceptPastedImages,
      removeImage,
      clearImages,
    } = useImageAttachments({
      imagesEnabled,
      onImageBlocked,
      pastedImageAlt: copy.composer.pastedImage,
      initialImages: initialDraft?.images,
      // With a draft key, the parking lot owns preview object URLs
      // across unmount; without one, the hook's unmount sweep applies.
      retainImagesOnUnmount: Boolean(draftKey) && !isControlled,
      // Drop follows typing: whenever the textarea accepts input, the
      // window accepts a drop (PRD 定案 6).
      dropEnabled: !disabled,
      onNonImagePaths: (paths) => void insertPathReferences(paths),
      onTextDropBlocked,
    });

    // Long-paste folding ([Pasted text #N +M lines]) + its registry and
    // caret restoration. `applyValue` is the uncontrolled commit path —
    // the hook only reaches it after clearing its own isControlled gate.
    const { handleTextPaste, expandPastePlaceholders, resetPasteRegistry } =
      usePasteFold({
        text,
        isControlled,
        textareaRef,
        applyValue: (next) => {
          setInternal(next);
          onChange?.(next);
        },
      });

    // Both placeholder families resolved: paste folds first, then file
    // references. Order doesn't matter (disjoint grammars); what matters
    // is that every submit / draft-save path goes through this single
    // helper so the two registries can't drift apart.
    const expandComposerPlaceholders = useCallback(
      (s: string) => expandFileRefPlaceholders(expandPastePlaceholders(s)),
      [expandFileRefPlaceholders, expandPastePlaceholders],
    );

    // Draft parking (write-through): every text / attachment change
    // updates the parked draft so unmount needs no save step (an
    // unmount-time save could race the image hook's URL bookkeeping).
    // Text is stored expanded — see lib/composer-draft.ts.
    useEffect(() => {
      if (!draftKey || isControlled) return;
      saveComposerDraft(draftKey, {
        text: expandComposerPlaceholders(text),
        images: pendingImages,
      });
    }, [
      draftKey,
      isControlled,
      text,
      pendingImages,
      expandComposerPlaceholders,
    ]);

    // Focus contract: an appearing composer takes the caret, window
    // activation restores it, and both yield to competing claims — see
    // lib/composer-focus.ts for the policy and the hook for the wiring.
    useComposerFocus(textareaRef, composerRootRef);

    const applyComposerText = useCallback(
      (
        next: string,
        options: {
          clearImagesAfterPrefill?: boolean;
          /** Select this range instead of parking the caret at the end
           * (a saved prompt's trailing `[…]` slot). */
          selection?: { start: number; end: number } | null;
        } = {},
      ) => {
        if (isControlled) {
          onChange?.(next);
        } else {
          setInternal(next);
        }
        // Programmatic prefill is not a user paste or drop — reset both
        // placeholder registries so counters start at #1 and no stale
        // entries linger.
        resetPasteRegistry();
        resetFileRefRegistry();
        if (options.clearImagesAfterPrefill) clearImages();
        // Focus + caret at end (or the requested selection) on the
        // next frame, after React has committed the new textarea value.
        // setSelectionRange before the commit lands at the old length.
        const selection = options.selection;
        requestAnimationFrame(() => {
          const ta = textareaRef.current;
          if (!ta) return;
          ta.focus();
          const end = ta.value.length;
          if (selection && selection.end <= end) {
            ta.setSelectionRange(selection.start, selection.end);
          } else {
            ta.setSelectionRange(end, end);
          }
        });
      },
      [isControlled, onChange, clearImages, resetPasteRegistry, resetFileRefRegistry],
    );

    // Imperative API for callers that need to seed the textarea
    // without rewiring as a controlled component. Adding it via ref
    // keeps the existing paste-fold internal-state refs intact for the
    // common typing path.
    useImperativeHandle(
      ref,
      () => ({
        prefillText(next: string) {
          applyComposerText(next, { clearImagesAfterPrefill: true });
        },
        focus() {
          textareaRef.current?.focus();
        },
      }),
      [applyComposerText],
    );

    // Auto-grow: reset height to `auto` (so scrollHeight reflects
    // content, not previous height) then snap to scrollHeight. Capped
    // at COMPOSER_MAX_HEIGHT_PX — beyond that the textarea scrolls
    // internally. ChatGPT / Claude / Notion all do this pattern; users
    // expect multi-line input to expand the composer rather than
    // disappear behind a fixed-height window.
    useEffect(() => {
      const el = textareaRef.current;
      if (!el) return;
      el.style.height = "auto";
      const next = Math.min(el.scrollHeight, COMPOSER_MAX_HEIGHT_PX);
      el.style.height = `${next}px`;
    }, [text]);

    const handleChange = (e: React.ChangeEvent<HTMLTextAreaElement>) => {
      const next = e.target.value;
      if (!isControlled) setInternal(next);
      onChange?.(next);
      const caret = e.target.selectionStart ?? next.length;
      if (!shouldShowSlashMenu(next, caret, composingRef.current)) {
        setSlashOpen(false);
        return;
      }
      const token = slashTokenAt(next, caret)!;
      setSlashOpen(true);
      setSlashQuery(token.query);
      setSlashStart(token.start);
      setSlashIndex(0);
    };

    const slashCommands = useMemo(
      () => filterCommands(getSlashCommands(), slashQuery),
      [slashQuery],
    );
    // Clamp on read: the list shrinks as the query narrows, and a stale
    // index must not point past the end.
    const slashActiveIndex =
      slashCommands.length === 0 ? 0 : Math.min(slashIndex, slashCommands.length - 1);

    const fillSlashCommand = (name: string) => {
      applyComposerText(applyCommandFill(text, slashStart, name).text);
      setSlashOpen(false);
    };

    const resetDraftAfterSubmit = () => {
      if (isControlled) {
        onChange?.("");
      } else {
        setInternal("");
      }
      resetPasteRegistry();
      resetFileRefRegistry();
      clearImages();
      // Synchronous drop: the write-through effect would clear the entry
      // on the next render, but submit can unmount this Composer first
      // (EmptyState → MainView switch) and resurrect the sent text.
      if (draftKey) dropComposerDraft(draftKey);
    };

    // ＋ → "files or images…" / "folders…": native path pickers. Files
    // take the drop's split (images attach, the rest become references);
    // folders are always references. Two rows because the native panel
    // can't pick files and folders at once.
    const handlePickPaths = async (kind: "files" | "folders") => {
      try {
        const picked = await openFileDialog({
          multiple: true,
          directory: kind === "folders",
        });
        if (!picked) return;
        const paths = Array.isArray(picked) ? picked : [picked];
        if (kind === "files") {
          acceptPickedPaths(paths);
        } else {
          await insertPathReferences(paths);
        }
      } catch (err) {
        // No Tauri runtime (web-only session) or dialog failure — the
        // click simply does nothing beyond this log.
        console.warn("[Composer] file picker failed", err);
      }
    };

    // Mode menu state. Goal stays on its own native path (budget wheel,
    // goal engine); the four GA modes ride along as `/slash` text. Only
    // one mode may be armed at a time, so arming either clears the other.
    const [armedMode, setArmedMode] = useState<ModeId | null>(null);
    const [modeArg, setModeArg] = useState("");
    // Structured params for the armed GA mode (eyebrow row, TASK-015);
    // folded into the free-text argument at send time (handleSubmit).
    const [modeParams, setModeParams] = useState<ModeParams>({});
    // A second `/hive` on a conversation whose group chat still runs needs
    // the user's go-ahead first: ending it kills Master + every Worker.
    const [hiveConflict, setHiveConflict] = useState<{
      running: HiveInstance[];
      send: () => void;
    } | null>(null);
    // 「工蜂模型」 options: the models this chat can already reach. Display
    // names are what the user recognises, deduped — two providers may share
    // one model name.
    const workerModelOptions = Array.from(
      new Set(
        (llms ?? [])
          .map((l) => l.displayName || l.name || "")
          .filter((n) => n !== ""),
      ),
    );

    const [promptsOpen, setPromptsOpen] = useState(false);
    const focusTextarea = () => {
      requestAnimationFrame(() => textareaRef.current?.focus());
    };

    const handlePaste = (e: React.ClipboardEvent<HTMLTextAreaElement>) => {
      // Image-bearing pastes belong to useImageAttachments; if it consumed
      // the paste, stop before the text / paste-fold path below.
      if (tryAcceptPastedImages(e)) return;
      handleTextPaste(e);
    };

    // `/btw` side questions deliberately bypass the stopMode gate
    // below — they're the explicit "ask while agent is running"
    // affordance. Detection lives at this level (not at the
    // App.tsx onSubmit) so the Composer can also flip the submit
    // button back from Stop to Send when /btw is staged.
    const sideQuestionStaged = isSideQuestion(text);

    const hasText = text.trim().length > 0;
    const hasSendableContent = hasText || hasPendingImages;

    // Outbound queue for the active session (galley#19): rendered as
    // chips above the composer box. Read directly from the stores —
    // the Composer is keyed per session, and threading these two reads
    // through every host (MainView / EmptyState) buys no reuse: the
    // empty screen has no active session and renders no strip.
    const activeSessionId = useSessionsStore((s) => s.activeSessionId);
    const queueItems = useQueueStore((s) =>
      activeSessionId ? (s.bySession[activeSessionId] ?? EMPTY_QUEUE) : EMPTY_QUEUE,
    );

    const {
      canShowGoalEntry,
      goalBlockedByActive,
      goalEntryDisabled,
      goalSubmitting,
      effectiveGoalArmed,
      goalBudgetMinutes,
      goalBlockedHintVisible,
      setGoalBudgetMinutes,
      handleGoalArmToggle,
      launchGoal,
      disarmGoal,
    } = useComposerGoal({
      onGoalSubmit,
      goal,
      hasActiveGoal,
      disabled,
      stopMode,
      requiresModelConfig,
      onConfigureModels,
      hasText,
      hasPendingImages,
      onImageBlocked,
      getSubmittableText: () => expandComposerPlaceholders(text).trim(),
      resetDraftAfterSubmit,
      focusTextarea: () => {
        requestAnimationFrame(() => textareaRef.current?.focus());
      },
    });

    // Ghost text (next-step suggestion): a derived condition, not a
    // one-shot event — typing hides it, deleting everything brings it
    // back, IME composition (non-empty text) hides it. No dismissed
    // flag by design (.scratch/composer-next-suggestion 定案 5).
    const ghostVisible = Boolean(
      ghostSuggestion &&
        text === "" &&
        !disabled &&
        !stopMode &&
        !effectiveGoalArmed &&
        // A non-goal armed mode renders ComposerModeEyebrow in normal flow
        // above the textarea; the ghost overlay is absolutely positioned at
        // the textarea's top, so both would land on the same line (issue #10).
        !armedMode &&
        !hasPendingImages,
    );

    const resolvedPlaceholder = effectiveGoalArmed
      ? copy.composer.goalPlaceholder
      : ghostVisible
        ? "" // the ghost overlay occupies the placeholder's visual slot
        : (placeholder ?? copy.composer.askAnything);

    const handleSubmit = () => {
      const expanded = expandComposerPlaceholders(text);
      const trimmed = expanded.trim();
      if ((!trimmed && !hasPendingImages) || disabled) return;
      if (requiresModelConfig) {
        onConfigureModels?.();
        return;
      }
      // No stopMode gate since the message queue (galley#19/#20):
      // onSubmit's owner (useMessageSend) routes a mid-run send into
      // Core's queue. /btw keeps its immediate side-question path there
      // too; images are toast-blocked there and keep the draft.
      if (effectiveGoalArmed) {
        void launchGoal();
        return;
      }
      // A non-goal mode turns the turn into `/cmd arg`. Goal itself never
      // reaches here: it takes the native launchGoal path above.
      if (armedMode && armedMode !== "goal") {
        // GA builders take one free-text argument: the eyebrow's free-text
        // box, the draft the user typed, and the structured `key=value`
        // tokens (workers defaults to 3), in that order. The draft has to be
        // in here — `hive` has no `target` param, so the composer body is the
        // only carrier a cluster goal can arrive in.
        const argWithParams = composeModeInvocationArg(
          armedMode,
          modeParams,
          modeArg,
          expanded,
        );
        const serialized = serializeModeInvocation(armedMode, argWithParams);
        if (!serialized.ok) return;
        const send = () => {
          const accepted = onSubmit?.(
            serialized.invocation.text,
            pendingImages,
          );
          if (accepted === false) return;
          resetDraftAfterSubmit();
          // A mode is one turn's framing, not a sticky setting: the eyebrow
          // used to stay armed after the send, so the next message silently
          // became another `/hive ...` (issue #10).
          setArmedMode(null);
          setModeArg("");
          setModeParams({});
        };
        if (armedMode !== "hive") {
          send();
          return;
        }
        // One running group chat per conversation (2026-12-09): a second
        // `/hive` on a conversation whose bound instance still runs has to
        // end that one first, and the user confirms before processes die.
        void (async () => {
          const running = await runningBoundHiveInstances(activeSessionId);
          if (running.length === 0) {
            send();
            return;
          }
          setHiveConflict({ running, send });
        })();
        return;
      }
      const submittedText = trimmed || copy.composer.imageOnlyFallback;
      const accepted = onSubmit?.(submittedText, pendingImages);
      if (accepted === false) return;
      resetDraftAfterSubmit();
    };

    const handleKeyDown = (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
      // IME guard: Enter confirming a pinyin candidate (or Escape
      // dismissing the candidate window) belongs to the IME — it must
      // not submit the draft or disarm Goal mode.
      if (isImeCompositionKeydown(e)) return;
      // While the completion list is up it owns the arrows / Enter / Tab /
      // Esc. Enter fills, never sends — the GUI never runs a command.
      if (slashOpen) {
        const action = menuKeyAction(e.key, slashActiveIndex, slashCommands.length);
        if (action?.type === "move") {
          e.preventDefault();
          setSlashIndex(action.index);
          return;
        }
        if (action?.type === "close") {
          e.preventDefault();
          setSlashOpen(false);
          return;
        }
        const picked = action?.type === "fill" ? slashCommands[action.index] : undefined;
        if (picked) {
          e.preventDefault();
          fillSlashCommand(picked.name);
          return;
        }
      }
      if (e.key === "Escape" && effectiveGoalArmed) {
        e.preventDefault();
        disarmGoal();
        return;
      }
      if (e.key === "Escape" && armedMode) {
        e.preventDefault();
        setArmedMode(null);
        setModeArg("");
        setModeParams({});
        return;
      }
      // Accept the ghost suggestion. Only reachable while the textarea
      // is empty (ghostVisible), so this never steals ArrowRight from
      // caret movement over typed text.
      if (e.key === "ArrowRight" && ghostVisible && ghostSuggestion) {
        e.preventDefault();
        applyComposerText(ghostSuggestion, { clearImagesAfterPrefill: false });
        return;
      }
      if (e.key === "Enter" && !e.shiftKey) {
        e.preventDefault();
        handleSubmit();
      }
    };

    return (
      <>
        {activeSessionId && (
          <ComposerQueueStrip
            sessionId={activeSessionId}
            items={queueItems}
            onRefill={(t) => {
              applyComposerText(t, { clearImagesAfterPrefill: false });
              requestAnimationFrame(() => textareaRef.current?.focus());
            }}
          />
        )}
        <div
          ref={composerRootRef}
          className={cn(
            "relative rounded-md border border-line bg-elevated px-3.5 pb-2 pt-3.5 shadow-card transition-[border-color,box-shadow,background-color] duration-(--motion-fast) ease-firm",
            "focus-within:border-brand focus-within:ring-[3px] focus-within:ring-brand/20",
            // Armed = the Composer wears the commission marker's dress
            // (GoalRunMarkers: 4px brand bar + brand-tint slab), so the
            // draft already looks like the marker Enter will produce.
            // That, not a confirm dialog, is the "you are in Goal mode"
            // signal (ticket 09). The slab is 70% brand-tint over
            // elevated, not full tint: on the live app full tint read a
            // shade too heavy for a surface you type into (JC, three-way
            // variant test 2026-09-17). Left bar stays brand-strong under
            // focus: `border-l-*` outranks the shorthand `border-brand`.
            effectiveGoalArmed &&
              "border-l-4 border-l-brand-strong bg-[color-mix(in_oklab,var(--color-brand-tint)_70%,var(--color-elevated))] focus-within:border-l-brand-strong",
            disabled && "opacity-60",
          )}
          // No HTML5 drag handlers: with dragDropEnabled true, drops
          // arrive through the native onDragDropEvent subscription inside
          // useImageAttachments; `isDropActive` below is fed from there.
        >
          {isDropActive && <ComposerDropOverlay imagesEnabled={imagesEnabled} />}
          {slashOpen && (
            <ComposerSlashMenu
              commands={slashCommands}
              activeIndex={slashActiveIndex}
              onHover={setSlashIndex}
              onFill={(command) => fillSlashCommand(command.name)}
            />
          )}
          {effectiveGoalArmed && (
            <ComposerModeEyebrow
              mode="goal"
              params={{ budgetMinutes: goalBudgetMinutes }}
              onChange={(key, value) => {
                if (
                  key === "budgetMinutes" &&
                  (value === null || typeof value === "number")
                ) {
                  setGoalBudgetMinutes(value);
                }
              }}
              onClear={disarmGoal}
              disabled={goalSubmitting}
            />
          )}
          {armedMode && armedMode !== "goal" && (
            <ComposerModeEyebrow
              mode={armedMode}
              params={modeParams}
              onChange={(key, value) =>
                setModeParams((prev) => ({ ...prev, [key]: value }))
              }
              onClear={() => {
                setArmedMode(null);
                setModeArg("");
                setModeParams({});
              }}
              disabled={disabled || stopMode || goalSubmitting}
            />
          )}
          {ghostVisible && (
            <div
              aria-hidden
              // Mirrors the textarea's box exactly (container padding +
              // font metrics) so the ghost sits where typed text would.
              // pointer-events-none keeps clicks landing in the textarea;
              // only the accept hint below opts back in.
              className="pointer-events-none absolute inset-x-3.5 top-3.5 flex items-baseline gap-2 overflow-hidden [font-size:var(--conversation-composer-size)] leading-[1.55]"
            >
              <span className="truncate text-ink-muted/50">
                {ghostSuggestion}
              </span>
              {/* Mouse users' accept path (keyboard has ArrowRight).
                  tabIndex -1: the parent is aria-hidden, so the button
                  must stay out of the tab order — AT users get the
                  same action via ArrowRight, announced through the
                  textarea's aria-describedby. */}
              <button
                type="button"
                tabIndex={-1}
                onClick={() =>
                  ghostSuggestion &&
                  applyComposerText(ghostSuggestion, {
                    clearImagesAfterPrefill: false,
                  })
                }
                className="pointer-events-auto shrink-0 cursor-pointer text-[11px] text-ink-muted/40 transition-colors duration-(--motion-fast) hover:text-ink-muted"
              >
                {copy.composer.ghostAcceptHint}
              </button>
            </div>
          )}
          {ghostVisible && ghostSuggestion && (
            <span id={ghostDescId} className="sr-only">
              {copy.composer.ghostSrDescription(ghostSuggestion)}
            </span>
          )}
          <textarea
            ref={textareaRef}
            rows={2}
            disabled={disabled}
            value={text}
            onChange={handleChange}
            onKeyDown={handleKeyDown}
            onCompositionStart={() => {
              composingRef.current = true;
            }}
            onCompositionEnd={() => {
              composingRef.current = false;
            }}
            onPaste={handlePaste}
            placeholder={resolvedPlaceholder}
            // Ghost affordances that the overlay can't carry itself:
            // native tooltip reveals a truncated suggestion in full
            // (the overlay is pointer-events-none, so hover lands
            // here), and aria-describedby announces it to AT.
            title={ghostVisible && ghostSuggestion ? ghostSuggestion : undefined}
            aria-describedby={
              ghostVisible && ghostSuggestion ? ghostDescId : undefined
            }
            style={{ maxHeight: COMPOSER_MAX_HEIGHT_PX }}
            // `resize-none` keeps the corner grab handle hidden — the
            // height auto-grows via the effect above, so manual resize
            // would just fight it. `overflow-y-auto` handles the rare
            // case where content exceeds the max-height cap.
            className="block w-full resize-none overflow-y-auto border-0 bg-transparent p-0 [font-size:var(--conversation-composer-size)] leading-[1.55] text-ink outline-none placeholder:text-ink-muted/50"
          />

          {pendingImages.length > 0 && (
            <ComposerImageStrip
              images={pendingImages}
              onPreview={setPreviewIndex}
              onRemove={removeImage}
            />
          )}

          <div className="mt-2 flex items-center gap-2">
            {/* ＋ opens left, like the chat apps people already know:
                the left side says what goes in and who answers, the
                right side only how it's sent (2026-10-03). It sits
                flush against the model phrase (no row gap): with the
                gap, ＋ read as a stray control 31px away from the
                model name. Files aren't gated on stopMode — a
                reference is plain text and queues like any message,
                same as a drop.

                Model + effort form ONE phrase (「grok-4.7 · high」): no
                row gap between them and no caret on either half
                (2026-10-03). The middle dot (same day) keeps
                the tier from reading as part of the model id — tier
                words double as model-name suffixes (o3-mini-high). It
                is plain text, not a target; each pill keeps its own
                hover box. The effort pill is deliberately NOT gated on
                `stopMode` / `disabled`: the engine reads the tier per
                request, so dialing it mid-run is legitimate and lands
                on the next call. */}
            <div className="flex min-w-0 items-center">
              <ComposerAddMenu
                disabled={disabled}
                imagesEnabled={imagesEnabled}
                onPickFiles={() => void handlePickPaths("files")}
                onPickFolders={() => void handlePickPaths("folders")}
                onOpenPrompts={() => setPromptsOpen(true)}
                onReturnFocus={focusTextarea}
              />
              <LLMPill
                llmDisplayName={llmDisplayName}
                llms={llms}
                onSelectLLM={onSelectLLM}
                llmConfigHint={llmConfigHint}
                onConfigureModels={onConfigureModels}
                onOpenLLMSwitcher={onOpenLLMSwitcher}
                disabled={disabled || stopMode}
                stopMode={stopMode}
                phraseLead={reasoningEffort !== undefined}
              />
              {reasoningEffort && (
                <>
                  <span
                    aria-hidden
                    className="shrink-0 select-none px-0.5 text-[12.5px] text-ink-muted/60"
                  >
                    ·
                  </span>
                  <EffortPill {...reasoningEffort} />
                </>
              )}
            </div>
            {goal && <GoalContextBadge goal={goal} />}

            <div className="ml-auto flex shrink-0 items-center gap-1.5">
              <ComposerModeMenu
                armedMode={armedMode}
                modeArg={modeArg}
                modeParams={modeParams}
                models={workerModelOptions}
                onParamsChange={(next) => {
                  setModeParams(next);
                  // Goal's ceiling lives in the composer's goal state; the
                  // menu's second step edits it live (§4 of 2026-12-09).
                  if (
                    armedMode === "goal" &&
                    (next.budgetMinutes === null ||
                      typeof next.budgetMinutes === "number")
                  ) {
                    setGoalBudgetMinutes(next.budgetMinutes);
                  }
                }}
                disabled={stopMode || goalSubmitting}
                gaRuntimeReady={gaRuntimeReady}
                onArm={(mode, arg, params) => {
                  if (mode === "goal") {
                    setArmedMode(null);
                    setModeArg("");
                    setModeParams({});
                    // The ceiling is picked in the menu now; hand the value
                    // to the native goal path and arm it.
                    const picked = params.budgetMinutes;
                    if (picked === null || typeof picked === "number") {
                      setGoalBudgetMinutes(picked);
                    }
                    if (!effectiveGoalArmed) handleGoalArmToggle();
                    return;
                  }
                  if (effectiveGoalArmed) disarmGoal();
                  setArmedMode(mode);
                  setModeArg(arg);
                  setModeParams({});
                }}
                onDisarm={() => {
                  setArmedMode(null);
                  setModeArg("");
                  setModeParams({});
                }}
              />
              {effectiveGoalArmed && (
                <ComposerGoalControls
                  canShowGoalEntry={canShowGoalEntry}
                  effectiveGoalArmed={effectiveGoalArmed}
                  goalBlockedByActive={goalBlockedByActive}
                  goalEntryDisabled={goalEntryDisabled}
                  requiresModelConfig={requiresModelConfig}
                  stopMode={stopMode}
                  onArmToggle={handleGoalArmToggle}
                />
              )}
              <ComposerActionSlot
                stopMode={stopMode}
                isSideQuestion={sideQuestionStaged}
                isStopping={isStopping}
                submitAckTick={submitAckTick}
                disabled={disabled}
                hasSendableContent={hasSendableContent}
                goalSubmitting={goalSubmitting}
                effectiveGoalArmed={effectiveGoalArmed}
                requiresModelConfig={requiresModelConfig}
                hasConfigureModels={Boolean(onConfigureModels)}
                onStop={onStop}
                onSubmit={handleSubmit}
              />
            </div>
          </div>
        </div>
        <ComposerFooterHint
          showFooterHint={showFooterHint}
          stopMode={stopMode}
          isStopping={isStopping}
          hasQueuedMessages={queueItems.length > 0}
          hasText={hasText}
          isSideQuestion={sideQuestionStaged}
          effectiveGoalArmed={effectiveGoalArmed}
          goalSubmitting={goalSubmitting}
          goalBlockedHintVisible={goalBlockedHintVisible}
          staticHint={staticHint}
        />
        <SavedPromptDialogs
          open={promptsOpen}
          onOpenChange={setPromptsOpen}
          currentText={text}
          disabled={disabled}
          onPrefill={(next) =>
            applyComposerText(next, {
              clearImagesAfterPrefill: false,
              selection: findPromptFillSlot(next),
            })
          }
          onReturnFocus={focusTextarea}
        />
        <ImagePreviewDialog
          images={previewImages}
          index={previewIndex}
          onIndexChange={setPreviewIndex}
        />
        <ConfirmActionDialog
          open={hiveConflict !== null}
          onOpenChange={(open) => {
            if (!open) setHiveConflict(null);
          }}
          title={copy.hiveBoard.replaceRunningTitle}
          body={copy.hiveBoard.replaceRunningBody(
            hiveConflict?.running[0]?.label ?? "",
          )}
          confirmLabel={copy.hiveBoard.replaceRunningAction}
          confirmVariant="warning"
          confirmIcon={<Power size={13} weight="thin" />}
          onConfirm={() => {
            const pending = hiveConflict;
            setHiveConflict(null);
            if (!pending) return;
            void (async () => {
              for (const instance of pending.running) {
                try {
                  await stopHiveInstance({
                    port: instance.port,
                    key: instance.key,
                  });
                } catch (err) {
                  console.warn("[Composer] stop_hive_instance failed", err);
                  useUiStore.getState().pushToast(
                    makeAppError({
                      category: "business",
                      severity: "error",
                      message: copy.hiveBoard.replaceRunningFailed,
                      hint: null,
                      retryable: true,
                      context: "composer_hive_replace",
                      traceback: null,
                    }),
                  );
                  return;
                }
              }
              pending.send();
            })();
          }}
        />
      </>
    );
  },
);

const EMPTY_QUEUE: never[] = [];

/**
 * The bound instances of `sessionId` that are still running. One running group
 * chat per conversation (2026-12-09), so a second `/hive` has to end these
 * before it can start. Best-effort: a listing failure just means "no
 * conflict", and the send goes ahead.
 */
async function runningBoundHiveInstances(
  sessionId: string | undefined,
): Promise<HiveInstance[]> {
  if (!sessionId) return [];
  try {
    const bindings = readBindings(window.localStorage);
    if ((bindings[sessionId] ?? []).length === 0) return [];
    const instances = await listHiveInstances();
    return runningBoundInstances(instances, bindings, sessionId);
  } catch {
    return [];
  }
}

function GoalContextBadge({ goal }: { goal: GoalBrief }) {
  const copy = useCopy();
  const label = goalPillLabel(goal.status, copy.topbar);
  return (
    <TooltipLabel text={copy.composer.goalContextBadgeTooltip}>
      <span
        className={cn(
          "inline-flex h-7 shrink-0 items-center gap-1 rounded-md border border-brand/25 bg-brand-soft px-2",
          "text-[12px] font-medium text-ink-soft",
        )}
      >
        <Target size={13} weight="thin" className="text-brand-strong" />
        {label}
      </span>
    </TooltipLabel>
  );
}
