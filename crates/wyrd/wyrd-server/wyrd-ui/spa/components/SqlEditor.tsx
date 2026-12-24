/**
 * Lazy-loaded Monaco SQL & compact WHERE predicate editor.
 *
 * Dynamically imports `monaco-editor` only when mounted so non-editor routes
 * (Account, Home, etc.) never download Monaco chunks. Configures a safe
 * main-thread worker stub for embedded Rust serving and exposes an accessible
 * input synchronization layer for keyboard and screen-reader users.
 */
import { useEffect, useRef, useState } from 'react';
import { cn, FOCUS } from '@spa/components/ui/core';
import { isDarkTheme } from '@spa/lib/theme';

type MonacoNamespace = typeof import('monaco-editor');
type MonacoEditorInstance = import('monaco-editor').editor.IStandaloneCodeEditor;

let monacoPromise: Promise<MonacoNamespace> | null = null;

function loadMonaco(): Promise<MonacoNamespace> {
  if (!monacoPromise) {
    if (typeof self !== 'undefined' && !('MonacoEnvironment' in self)) {
      (self as unknown as { MonacoEnvironment: { getWorker: () => Worker } }).MonacoEnvironment = {
        getWorker: () => {
          const blob = new Blob(['self.onmessage = () => {};'], { type: 'application/javascript' });
          return new Worker(URL.createObjectURL(blob));
        },
      };
    }
    monacoPromise = import('monaco-editor');
  }
  return monacoPromise;
}

const THEME_NAME = 'wyrd-theme';

/**
 * Redefines the Wyrd theme from the CSS tokens active now and applies it.
 * Monaco cannot read CSS variables, and its theme is global to the page.
 */
function applyMonacoTheme(monaco: MonacoNamespace, mode: SqlEditorProps['mode']) {
  const styles = getComputedStyle(document.documentElement);
  const token = (name: string) => styles.getPropertyValue(name).trim();
  const text = token('--code-text');
  const muted = token('--code-muted');
  const keyword = token('--code-keyword');
  monaco.editor.defineTheme(THEME_NAME, {
    base: isDarkTheme() ? 'vs-dark' : 'vs',
    inherit: true,
    colors: {
      'editor.background': token(mode === 'where' ? '--surface-2' : '--code-bg'),
      'editor.foreground': text,
      'editorCursor.foreground': token('--declare'),
      'editor.selectionBackground': token('--declare-soft'),
      'editor.lineHighlightBorder': token('--border-soft'),
      'editorLineNumber.foreground': muted,
      'editorLineNumber.activeForeground': text,
    },
    // The base themes color the `.sql` names, which outrank the plain ones.
    rules: [
      { token: 'keyword', foreground: keyword },
      { token: 'operator.sql', foreground: keyword },
      { token: 'predefined.sql', foreground: keyword },
      { token: 'string.sql', foreground: token('--code-string') },
      { token: 'number', foreground: token('--code-number') },
      { token: 'comment', foreground: muted },
      { token: 'delimiter', foreground: text },
    ],
  });
  monaco.editor.setTheme(THEME_NAME);
}

function placeCursor(editor: MonacoEditorInstance, offset: number | undefined) {
  const model = editor.getModel();
  if (offset === undefined || !model) return;
  const position = model.getPositionAt(offset);
  editor.setPosition(position);
  editor.revealPosition(position);
}

export interface SqlEditorProps {
  readonly value: string;
  readonly onChange: (value: string) => void;
  readonly onSubmit?: (value: string) => void;
  readonly mode: 'where' | 'sql';
  readonly placeholder?: string;
  readonly ariaLabel: string;
  readonly className?: string;
  readonly readOnly?: boolean;
  /** Where the insertion point starts, and where it goes when `value` changes from outside. */
  readonly cursor?: number;
  readonly onCursorChange?: (offset: number) => void;
  /** Pixels the whole text needs. A `sql` editor fills its positioned parent, which decides how much of that to give. */
  readonly onContentHeight?: (height: number) => void;
}

export function SqlEditor({
  value,
  onChange,
  onSubmit,
  mode,
  placeholder,
  ariaLabel,
  className,
  readOnly = false,
  cursor,
  onCursorChange,
  onContentHeight,
}: SqlEditorProps) {
  const containerRef = useRef<HTMLDivElement>(null);
  const editorRef = useRef<MonacoEditorInstance | null>(null);
  const latestRef = useRef({ value, onChange, onSubmit, onCursorChange, onContentHeight, cursor });
  latestRef.current = { value, onChange, onSubmit, onCursorChange, onContentHeight, cursor };
  const [ready, setReady] = useState(false);
  const [boxHeight, setBoxHeight] = useState(32);

  useEffect(() => {
    let disposed = false;
    let instance: MonacoEditorInstance | null = null;
    let themeObserver: MutationObserver | null = null;
    void loadMonaco()
      .then((monaco) => {
        if (disposed || !containerRef.current) return;
        applyMonacoTheme(monaco, mode);
        themeObserver = new MutationObserver(() => applyMonacoTheme(monaco, mode));
        themeObserver.observe(document.documentElement, { attributes: true, attributeFilter: ['class'] });
        instance = monaco.editor.create(containerRef.current, {
          // The text may have changed while Monaco loaded.
          value: latestRef.current.value,
          language: 'sql',
          theme: THEME_NAME,
          minimap: { enabled: false },
          lineNumbers: mode === 'sql' ? 'on' : 'off',
          glyphMargin: false,
          folding: mode === 'sql',
          lineDecorationsWidth: 8,
          lineNumbersMinChars: mode === 'sql' ? 3 : 0,
          scrollBeyondLastLine: false,
          wordWrap: 'on',
          readOnly,
          fontSize: mode === 'where' ? 13 : 12.5,
          fontFamily: 'var(--font-mono)',
          bracketPairColorization: { enabled: false },
          renderLineHighlight: mode === 'where' ? 'none' : 'line',
          renderLineHighlightOnlyWhenFocus: false,
          lineHeight: 20,
          padding: mode === 'where' ? { top: 6, bottom: 6 } : { top: 12, bottom: 12 },
          ...(mode === 'where' && {
            matchBrackets: 'never' as const,
            occurrencesHighlight: 'off' as const,
            selectionHighlight: false,
          }),
          automaticLayout: true,
          overviewRulerLanes: 0,
          hideCursorInOverviewRuler: true,
          scrollbar: {
            vertical: mode === 'where' ? 'hidden' : 'auto',
            horizontal: 'auto',
          },
          ariaLabel,
        });
        editorRef.current = instance;
        // Before the listeners, so putting the text in is not reported as an edit.
        if (instance.getValue() !== latestRef.current.value) instance.setValue(latestRef.current.value);
        setReady(true);

        const updateHeight = () => {
          if (!instance) return;
          const height = instance.getContentHeight();
          // One to four 20px lines plus the 12px padding.
          if (mode === 'where') setBoxHeight(Math.max(32, Math.min(92, height)));
          else latestRef.current.onContentHeight?.(height);
        };
        updateHeight();
        placeCursor(instance, latestRef.current.cursor);
        instance.onDidChangeCursorPosition(({ position, reason }) => {
          // A flush is `setValue` resetting the position, not the reader moving it.
          if (reason === monaco.editor.CursorChangeReason.ContentFlush) return;
          const offset = instance?.getModel()?.getOffsetAt(position);
          if (offset !== undefined) latestRef.current.onCursorChange?.(offset);
        });
        // Also fires when a width change rewraps the text.
        instance.onDidContentSizeChange(updateHeight);

        instance.onDidChangeModelContent(() => {
          if (!instance) return;
          latestRef.current.onChange(instance.getValue());
        });

        instance.onKeyDown((e) => {
          if (!instance) return;
          if (mode === 'where' && e.keyCode === monaco.KeyCode.Enter && !e.shiftKey) {
            e.preventDefault();
            latestRef.current.onSubmit?.(instance.getValue());
          } else if (
            mode === 'sql' &&
            e.keyCode === monaco.KeyCode.Enter &&
            (e.metaKey || e.ctrlKey)
          ) {
            e.preventDefault();
            latestRef.current.onSubmit?.(instance.getValue());
          }
        });
      })
      .catch(() => {
        // Fallback textarea remains usable if Monaco cannot load in jsdom/constrained browsers.
      });

    return () => {
      disposed = true;
      themeObserver?.disconnect();
      editorRef.current = null;
      instance?.dispose();
    };
  }, [ariaLabel, mode, readOnly]);

  // Synchronize external value updates (e.g. URL Back/Forward or Clear button) into Monaco.
  useEffect(() => {
    const inst = editorRef.current;
    if (inst && inst.getValue() !== value) {
      inst.setValue(value);
      placeCursor(inst, latestRef.current.cursor);
    }
  }, [value]);

  return (
    <div
      className={cn(
        'relative rounded-[2px] border border-[var(--border)]',
        mode === 'where' ? 'bg-[var(--surface-2)]' : 'bg-[var(--code-bg)]',
        className,
      )}
    >
      {/* Accessible synchronized input fallback while Monaco initializes or for direct keyboard/form tests */}
      <textarea
        aria-label={ariaLabel}
        value={value}
        readOnly={readOnly}
        placeholder={placeholder}
        rows={mode === 'where' ? 1 : 8}
        onChange={(event) => onChange(event.currentTarget.value)}
        onSelect={(event) => onCursorChange?.(event.currentTarget.selectionStart)}
        onKeyDown={(event) => {
          if (mode === 'where' && event.key === 'Enter' && !event.shiftKey) {
            event.preventDefault();
            onSubmit?.(event.currentTarget.value);
          } else if (mode === 'sql' && event.key === 'Enter' && (event.metaKey || event.ctrlKey)) {
            event.preventDefault();
            onSubmit?.(event.currentTarget.value);
          }
        }}
        className={cn(
          'block w-full resize-none border-0 bg-transparent px-2 py-[6px] font-mono text-[var(--code-text)] placeholder:text-[var(--code-muted)]',
          mode === 'where' ? 'text-[13px] leading-[20px]' : 'h-full text-[12.5px]',
          FOCUS,
          ready && 'sr-only',
        )}
      />
      <div
        ref={containerRef}
        data-testid={mode === 'where' ? 'monaco-where-editor' : 'monaco-sql-editor'}
        style={{ height: mode === 'where' ? `${boxHeight}px` : '100%' }}
        className={cn('w-full overflow-hidden', !ready && 'hidden')}
      />
    </div>
  );
}
