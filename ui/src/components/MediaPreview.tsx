import { m } from "../paraglide/messages.js";
import { ltr } from "../i18n";
import { lazy, Suspense, useContext, useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import type { FilePresentation } from "../api";
import { ImageMenu } from "./ImageMenu";
import { MediaCopyButton, MediaDownloadButton, MediaToolbarSlot } from "./mediaToolbar";
import { MediaUnavailable, mediaUnavailable } from "./MediaUnavailable";
import { Spinner } from "./ui";

// PDF.js is large, so it loads with the first PDF rather than the dashboard. A
// tab left open across an update asks for a chunk the new build doesn't have.
const PdfPreview = lazy(() =>
  import("./PdfPreview").catch((error: unknown) => {
    console.error("PDF viewer failed to load", error);
    return { default: DownloadFallback };
  }),
);

export type MediaPreviewKind = Exclude<FilePresentation, "text" | "unknown" | "download">;

export function mediaPreviewKind(
  presentation: FilePresentation | undefined,
): MediaPreviewKind | null {
  if (
    presentation === "image" ||
    presentation === "audio" ||
    presentation === "video" ||
    presentation === "pdf" ||
    presentation === "slides"
  ) {
    return presentation;
  }
  return null;
}

function DownloadFallback({ url, name, explain = true }: { url: string; name: string; explain?: boolean }) {
  return (
    <div className="file-view-note py-2.5 px-4 text-sm text-muted">
      {explain && <>{m.media_preview_this_browser_can_t_preview_this_media_format()}{" "}</>}
      <a href={url} download={name}>{m.media_preview_download()} {ltr(name)}</a>
    </div>
  );
}

/**
 * orx converts the deck to a PDF on the machine it runs on (`?as=pdf`) and the
 * PDF viewer shows it. Fetched here rather than handed to PDF.js as a URL so a
 * conversion that can't run (no LibreOffice) shows its reason, not a blank page.
 */
function SlidesPreview({ url, name, onError }: { url: string; name: string; onError: () => void }) {
  const [state, setState] = useState<{ pdf: string } | { error: string } | null>(null);

  useEffect(() => {
    const controller = new AbortController();
    let pdf: string | null = null;
    setState(null);
    fetch(`${url}${url.includes("?") ? "&" : "?"}as=pdf`, { signal: controller.signal })
      .then(async (response) => {
        if (!response.ok) {
          const body = (await response.json().catch(() => null)) as { error?: string } | null;
          throw new Error(body?.error ?? `HTTP ${response.status}`);
        }
        const blob = await response.blob();
        if (controller.signal.aborted) return;
        pdf = URL.createObjectURL(blob);
        setState({ pdf });
      })
      .catch((error: unknown) => {
        if (!controller.signal.aborted) {
          setState({ error: error instanceof Error ? error.message : String(error) });
        }
      });
    return () => {
      controller.abort();
      if (pdf) URL.revokeObjectURL(pdf);
    };
  }, [url]);

  if (!state) {
    return (
      <div className="flex min-h-0 flex-1 items-center justify-center">
        <Spinner />
      </div>
    );
  }
  if ("error" in state) {
    return (
      <div role="alert" className="file-view-note py-2.5 px-4 text-sm text-muted">
        {m.common_failed_to_load({ error: state.error })}{" "}
        <a href={url} download={name}>{m.media_preview_download()} {ltr(name)}</a>
      </div>
    );
  }
  return (
    <Suspense
      fallback={
        <div className="flex min-h-0 flex-1 items-center justify-center">
          <Spinner />
        </div>
      }
    >
      <PdfPreview key={state.pdf} url={state.pdf} name={name} download={false} onError={onError} />
    </Suspense>
  );
}

export function MediaPreview({
  kind,
  url,
  name,
  download = true,
}: {
  kind: MediaPreviewKind;
  url: string;
  name: string;
  /** Off where the surrounding view already offers its own download control. */
  download?: boolean;
}) {
  const [failed, setFailed] = useState(false);
  const toolbarSlot = useContext(MediaToolbarSlot);
  const image = useRef<HTMLImageElement>(null);

  useEffect(() => setFailed(false), [kind, url]);

  if ((kind === "video" || kind === "audio") && mediaUnavailable()) return <div>
    <MediaUnavailable /><DownloadFallback url={url} name={name} explain={false} />
  </div>;

  if (failed) return <DownloadFallback url={url} name={name} />;

  let preview;
  if (kind === "image") {
    preview = (
      <div className="fpreview-image flex min-h-0 flex-1 items-start justify-center overflow-auto p-6 [&_img]:max-w-full [&_img]:h-auto [&_img]:border [&_img]:border-border [&_img]:rounded-sm">
        <ImageMenu src={url} name={name}><img ref={image} src={url} alt={name} onError={() => setFailed(true)} /></ImageMenu>
      </div>
    );
  } else if (kind === "audio") {
    preview = (
      <div className="flex min-h-0 flex-1 items-center justify-center p-6">
        <audio
          className="w-full max-w-160"
          controls
          preload="metadata"
          src={url}
          aria-label={name}
          onError={() => setFailed(true)}
       />
      </div>
    );
  } else if (kind === "video") {
    preview = (
      <div className="flex min-h-0 flex-1 items-center justify-center p-6">
        <video
          className="max-h-full max-w-full rounded-sm border border-border"
          controls
          preload="metadata"
          src={url}
          aria-label={name}
          onError={() => setFailed(true)}
       />
      </div>
    );
  } else if (kind === "slides") {
    preview = <SlidesPreview url={url} name={name} onError={() => setFailed(true)} />;
  } else {
    preview = (
      <Suspense
        fallback={
          <div className="flex min-h-0 flex-1 items-center justify-center">
            <Spinner />
          </div>
        }
      >
        <PdfPreview key={url} url={url} name={name} download={download} onError={() => setFailed(true)} />
      </Suspense>
    );
  }

  return (
    <div className="flex h-full min-h-0 flex-col">
      {preview}
      {/* PdfPreview renders its own so the button stays after its lazily mounted controls. */}
      {download && kind !== "pdf" && toolbarSlot &&
        createPortal(<>
          {kind === "image" && <MediaCopyButton image={image} />}
          <MediaDownloadButton url={url} name={name} />
        </>, toolbarSlot)}
    </div>
  );
}
