import { useEffect, useRef, useState } from "react";
import { api, apiErrorMessage, type GarminStatus, type GarminSyncProgress } from "../lib/api";
import { useTranslation } from "../lib/i18n";
import { openExternalLink } from "../lib/links";

type Dialog = { type: "progress" } | { type: "error"; message: string };

function GarminSyncDialog({ dialog, progress, onClose }: {
  dialog: Dialog;
  progress: GarminSyncProgress | null;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  const ref = useRef<HTMLDialogElement>(null);
  useEffect(() => {
    if (ref.current && !ref.current.open) ref.current.showModal();
  }, []);

  function close() {
    ref.current?.close();
    onClose();
  }

  const finished = progress?.phase === "finished";
  const hasTotal = !!progress?.total;
  return (
    <dialog className="bulk-progress-modal garmin-sync-dialog" ref={ref} aria-labelledby="garmin-sync-title" onCancel={(event) => {
      event.preventDefault();
      close();
    }}>
      <h3 className="bulk-progress-title" id="garmin-sync-title">{t("garmin.title")}</h3>
      {dialog.type === "error" ? (
        <p className="garmin-error" role="alert">{dialog.message}</p>
      ) : (
        <>
          {!finished && (
            <>
              <progress
                className="garmin-progress"
                aria-label={t("garmin.sync")}
                value={hasTotal ? progress.processed : undefined}
                max={hasTotal ? progress.total : undefined}
              />
              <p className="small" role="status">
                {progress?.rate_limited ? t("garmin.rateLimited") : hasTotal
                  ? t("garmin.downloadProgress", { processed: progress.processed, total: progress.total })
                  : t("garmin.listing")}
              </p>
            </>
          )}
          {finished && (
            <div role="status" className="garmin-result">
              {progress.downloaded > 0 && (
                <p>{t(progress.downloaded === 1 ? "garmin.oneDownloaded" : "garmin.filesDownloaded", { count: progress.downloaded })} {t("garmin.importDownloaded")}</p>
              )}
              {progress.downloaded === 0 && progress.errors.length === 0 && <p>{t("garmin.noNewFiles")}</p>}
              {progress.without_fit > 0 && <p className="small">{t("garmin.withoutFit", { count: progress.without_fit })}</p>}
            </div>
          )}
          {progress && progress.errors.length > 0 && (
            <ul className="garmin-error" role="alert">
              {progress.errors.map((error, index) => <li key={index}>{error}</li>)}
            </ul>
          )}
        </>
      )}
      <button className="btn-secondary" type="button" onClick={close}>
        {t("garmin.close")}
      </button>
    </dialog>
  );
}

export function useGarminSettings(open: boolean) {
  const { t } = useTranslation();
  const [status, setStatus] = useState<GarminStatus | null>(null);
  const [key, setKey] = useState("");
  const [loading, setLoading] = useState(true);
  const [action, setAction] = useState<"saving" | "starting" | null>(null);
  const [dialog, setDialog] = useState<Dialog | null>(null);
  const progress = status?.progress;
  const running = !!progress && progress.phase !== "finished";
  const canSync = status?.has_api_key === true && !loading && action === null;
  const errorFallback = t("garmin.requestFailed");

  useEffect(() => {
    if (!open) {
      setKey("");
      setLoading(true);
      return;
    }
    let cancelled = false;
    setLoading(true);
    void api.getGarminStatus()
      .then((value) => { if (!cancelled) setStatus(value); })
      .catch((error) => {
        if (cancelled) return;
        setStatus((previous) => previous && { ...previous, has_api_key: false });
        setDialog({ type: "error", message: apiErrorMessage(error, errorFallback) });
      })
      .finally(() => { if (!cancelled) setLoading(false); });
    return () => { cancelled = true; };
  }, [open, errorFallback]);

  useEffect(() => {
    if (!running) return;
    let cancelled = false;
    let timeout: ReturnType<typeof setTimeout>;
    let reportedError = false;
    async function refresh() {
      try {
        const value = await api.getGarminStatus();
        if (cancelled) return;
        setStatus(value);
        if (value.progress?.phase === "finished" && value.progress.errors.length > 0) {
          setDialog({ type: "progress" });
        }
      } catch (error) {
        if (!cancelled && !reportedError) {
          reportedError = true;
          setDialog({ type: "error", message: apiErrorMessage(error, errorFallback) });
        }
      }
      if (!cancelled) timeout = setTimeout(refresh, 1000);
    }
    void refresh();
    return () => {
      cancelled = true;
      clearTimeout(timeout);
    };
  }, [running, errorFallback]);

  async function saveKey(value: string | null) {
    setAction("saving");
    try {
      await api.setGarminKey(value);
      setKey("");
      setStatus({ has_api_key: value !== null, progress: null });
    } catch (error) {
      setDialog({ type: "error", message: apiErrorMessage(error, errorFallback) });
    } finally {
      setAction(null);
    }
  }

  async function startDownload() {
    if (!canSync) return;
    setDialog({ type: "progress" });
    if (running) return;
    setAction("starting");
    try {
      const progress = await api.startGarminSync();
      setStatus({ has_api_key: true, progress });
    } catch (error) {
      setDialog({ type: "error", message: apiErrorMessage(error, errorFallback) });
    } finally {
      setAction(null);
    }
  }

  const canEditKey = !loading && !action && !running;
  const settings = (
    <section className="storage-box" aria-labelledby="garmin-settings-title">
      <strong id="garmin-settings-title">{t("garmin.title")}</strong>
      <form className="garmin-key-form" onSubmit={(event) => {
        event.preventDefault();
        if (canEditKey && key.trim()) void saveKey(key.trim());
      }}>
        <label className="small" htmlFor="garmin-api-key">{t("garmin.apiKey")}</label>
        <div className="garmin-key-row">
          <input id="garmin-api-key" type="password" value={key} onChange={(event) => setKey(event.target.value)}
            autoComplete="off" spellCheck={false} disabled={!canEditKey} />
          <button className="btn-primary" type="submit" disabled={!canEditKey || !key.trim()}>{t("sidebar.save")}</button>
        </div>
      </form>
      {status?.has_api_key ? <p className="small" role="status">{t("garmin.keySaved")}</p> : (
        <a className="small" href="https://connect.garmin.com/app/settings/personalApiToken" target="_blank"
          rel="noopener noreferrer" onClick={openExternalLink}>{t("garmin.getKey")}</a>
      )}
      <div className="garmin-actions">
        <button className="btn-primary" type="button" onClick={() => void startDownload()} disabled={!canSync}>
          {t(running ? "garmin.viewProgress" : "garmin.sync")}
        </button>
        {status?.has_api_key && (
          <button className="btn-secondary" type="button" disabled={!canEditKey} onClick={() => void saveKey(null)}>
            {t("garmin.removeKey")}
          </button>
        )}
        {progress?.phase === "finished" && (
          <button className="btn-secondary" type="button" disabled={!!action} onClick={() => setDialog({ type: "progress" })}>
            {t("garmin.viewResult")}
          </button>
        )}
      </div>
    </section>
  );
  const popup = dialog && (
    <GarminSyncDialog
      dialog={dialog}
      progress={action === "starting" ? null : progress ?? null}
      onClose={() => setDialog(null)}
    />
  );
  return { settings, popup };
}
