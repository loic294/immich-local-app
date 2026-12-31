import { useState } from "react";
import { updateAccountServerUrl, type Account } from "../../api/tauri";
import { useI18n } from "../../i18n";

interface AccountServerUrlSettingsProps {
  accounts: Account[];
}

export function AccountServerUrlSettings({ accounts }: AccountServerUrlSettingsProps) {
  const { t } = useI18n();
  const [drafts, setDrafts] = useState<Record<string, string>>({});
  const [saving, setSaving] = useState<string | null>(null);
  const [error, setError] = useState<{ accountId: string; message: string } | null>(null);

  const save = async (accountId: string, serverUrl: string) => {
    setSaving(accountId);
    setError(null);
    console.info("[accounts:url] saving", { accountId });
    try {
      await updateAccountServerUrl(accountId, serverUrl);
      console.info("[accounts:url] saved; reloading sessions", { accountId });
      window.location.reload();
    } catch (saveError) {
      console.error("[accounts:url] save failed", { accountId, error: saveError });
      setError({ accountId, message: String(saveError) });
      setSaving(null);
    }
  };

  return (
    <section className="mt-5 space-y-3 border-t border-base-300 pt-4">
      <div>
        <h3 className="font-semibold">{t("settings.accountServerUrls")}</h3>
        <p className="text-sm text-base-content/70">{t("settings.accountServerUrlsHelp")}</p>
      </div>
      {accounts.map((account) => {
        const draft = drafts[account.id] ?? account.serverUrl;
        const inputId = `account-server-url-${account.id}`;
        const errorId = `${inputId}-error`;
        return (
          <form
            key={account.id}
            className="rounded-box border border-base-300 bg-base-200 p-3"
            onSubmit={(event) => {
              event.preventDefault();
              if (saving === null) void save(account.id, draft.trim());
            }}
          >
            <label className="fieldset-legend" htmlFor={inputId}>
              {account.userName || account.userEmail || account.userId}
            </label>
            <div className="flex flex-col gap-2 sm:flex-row">
              <input
                id={inputId}
                type="url"
                required
                className="input w-full min-w-0 flex-1"
                aria-label={t("settings.accountServerUrl")}
                aria-describedby={error?.accountId === account.id ? errorId : undefined}
                aria-invalid={error?.accountId === account.id || undefined}
                value={draft}
                disabled={saving !== null}
                onChange={(event) => {
                  const value = event.currentTarget.value;
                  setDrafts((current) => ({ ...current, [account.id]: value }));
                  if (error?.accountId === account.id) setError(null);
                }}
              />
              <button
                type="submit"
                className="btn btn-primary"
                disabled={saving !== null || !draft.trim() || draft.trim() === account.serverUrl}
              >
                {saving === account.id ? t("settings.saving") : t("settings.saveAccountServerUrl")}
              </button>
            </div>
            {error?.accountId === account.id && (
              <p id={errorId} role="alert" className="mt-2 text-sm text-error">
                {t("settings.accountServerUrlFailed")} {error.message}
              </p>
            )}
          </form>
        );
      })}
    </section>
  );
}
