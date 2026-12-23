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

export interface SqlEditorProps {
  readonly value: string;
  readonly onChange: (value: string) => void;
  readonly onSubmit?: (value: string) => void;
  readonly mode: 'where' | 'sql';
  readonly placeholder?: string;
  readonly ariaLabel: string;
  readonly className?: string;
  readonly height?: number;
  readonly readOnly?: boolean;
}

export function SqlEditor({
  value,
  onChange,
  onSubmit,
  mode,
  placeholder,
  ariaLabel,
  className,
  height = mode === 'where' ? 36 : 220,
  readOnly = false,
}: SqlEditorProps) {
  const containerRef = useRef<HTMLDivElement>(null);
  const editorRef = useRef<MonacoEditorInstance | null>(null);
  const latestRef = useRef({ onChange, onSubmit });
  latestRef.current = { onChange, onSubmit };
  const [ready, setReady] = useState(false);
  const [boxHeight, setBoxHeight] = useState(height);

  useEffect(() => {
    let disposed = false;
    let instance: MonacoEditorInstance | null = null;
    void loadMonaco()
      .then((monaco) => {
        if (disposed || !containerRef.current) return;
        instance = monaco.editor.create(containerRef.current, {
          value,
          language: 'sql',
          theme: isDarkTheme() ? 'vs-dark' : 'vs',
          minimap: { enabled: false },
          lineNumbers: mode === 'sql' ? 'on' : 'off',
          glyphMargin: false,
          folding: mode === 'sql',
          lineDecorationsWidth: mode === 'sql' ? 8 : 4,
          lineNumbersMinChars: mode === 'sql' ? 3 : 0,
          scrollBeyondLastLine: false,
          wordWrap: 'on',
          readOnly,
          fontSize: 12.5,
          fontFamily: 'var(--font-mono)',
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
        setReady(true);

        const updateHeight = () => {
          if (!instance || mode !== 'where') return;
          const contentHeight = Math.max(32, Math.min(96, instance.getContentHeight() + 6));
          setBoxHeight(contentHeight);
        };
        updateHeight();

        instance.onDidChangeModelContent(() => {
          if (!instance) return;
          const next = instance.getValue();
          latestRef.current.onChange(next);
          updateHeight();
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
      editorRef.current = null;
      instance?.dispose();
    };
  }, [ariaLabel, mode, readOnly]);

  // Synchronize external value updates (e.g. URL Back/Forward or Clear button) into Monaco.
  useEffect(() => {
    const inst = editorRef.current;
    if (inst && inst.getValue() !== value) {
      inst.setValue(value);
    }
  }, [value]);

  return (
    <div
      className={cn(
        'relative rounded-[2px] border border-[var(--border)] bg-[var(--surface)]',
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
          'w-full resize-none border-0 bg-transparent px-2.5 py-1.5 font-mono text-[12.5px] text-[var(--text)] placeholder:text-[var(--muted)]',
          FOCUS,
          ready && 'sr-only',
        )}
      />
      <div
        ref={containerRef}
        data-testid={mode === 'where' ? 'monaco-where-editor' : 'monaco-sql-editor'}
        style={{ height: `${boxHeight}px` }}
        className={cn('w-full overflow-hidden', !ready && 'hidden')}
      />
    </div>
  );
}
