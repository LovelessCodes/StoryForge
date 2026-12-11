import { Loader2 } from "lucide-react";
import { useState } from "react";
import { useTranslation } from "react-i18next";

import { Button } from "@/components/ui/button";
import { Progress } from "@/components/ui/progress";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import {
  Sheet,
  SheetContent,
  SheetDescription,
  SheetFooter,
  SheetHeader,
  SheetTitle,
} from "@/components/ui/sheet";
import { Skeleton } from "@/components/ui/skeleton";
import { useInstalledVersions } from "@/hooks/use-installed-versions";
import {
  useInstallOptimum,
  useOptimumStatus,
  useOptimumVersions,
  type OptimumManifestInfo,
  type OptimumProgress,
  type OptimumProgressPhase,
} from "@/hooks/use-optimum";
import { optimumVersionName } from "@/lib/helpers";

/** The four states the sheet body can be in, each its own component so no one
 * function has to carry the whole state table. */
function ManifestSkeleton() {
  return (
    <div className="grid gap-2">
      <Skeleton className="h-3.5 w-40" />
      <Skeleton className="h-3 w-56" />
    </div>
  );
}

function UnsupportedSystemBody() {
  const { t } = useTranslation();
  return (
    <div className="grid gap-1.5">
      <p className="text-sm">{t("versions.optimum.sheet.unsupportedSystem")}</p>
      <p className="text-muted-foreground text-xs">{t("versions.optimum.sheet.platformNote")}</p>
    </div>
  );
}

function ManifestUnavailableBody({
  isFetching,
  onRetry,
}: {
  isFetching: boolean;
  onRetry: () => void;
}) {
  const { t } = useTranslation();
  return (
    <div className="grid gap-3">
      <p className="text-sm">{t("versions.optimum.sheet.manifestUnavailable")}</p>
      <div>
        <Button variant="outline" size="sm" disabled={isFetching} onClick={onRetry}>
          {isFetching && <Loader2 className="animate-spin" />}
          {t("versions.optimum.sheet.retry")}
        </Button>
      </div>
    </div>
  );
}

function NoBuildBody({ base }: { base: string }) {
  const { t } = useTranslation();
  return (
    <p className="text-sm">{t("versions.optimum.sheet.noBuildForVersion", { version: base })}</p>
  );
}

const LATEST = "latest";

/** Release picker; hidden when the release list could not be read. */
function OptimumVersionSelect({
  latestVersion,
  onValueChange,
  value,
  versions,
}: {
  latestVersion: string;
  onValueChange: (value: string) => void;
  value: string;
  versions: string[];
}) {
  const { t } = useTranslation();
  if (versions.length === 0) return null;
  return (
    <div className="grid gap-1.5">
      <span className="text-xs font-medium">{t("versions.optimum.sheet.versionLabel")}</span>
      <Select
        items={[
          {
            label: t("versions.optimum.sheet.versionLatest", { version: latestVersion }),
            value: LATEST,
          },
          ...versions.map((version) => ({ label: version, value: version })),
        ]}
        value={value}
        onValueChange={(next) => next && onValueChange(next)}
      >
        <SelectTrigger className="w-full" aria-label={t("versions.optimum.sheet.versionLabel")}>
          <SelectValue />
        </SelectTrigger>
        <SelectContent>
          <SelectItem value={LATEST}>
            {t("versions.optimum.sheet.versionLatest", { version: latestVersion })}
          </SelectItem>
          {versions.map((version) => (
            <SelectItem key={version} value={version}>
              {version}
            </SelectItem>
          ))}
        </SelectContent>
      </Select>
      <p className="text-muted-foreground text-[11px]">{t("versions.optimum.sheet.versionHint")}</p>
    </div>
  );
}

function ReadyBody({
  base,
  manifest,
  versions,
  actionLabel,
  pending,
  progress,
  showCancelling,
  onCancel,
  onInstall,
}: {
  base: string;
  manifest: OptimumManifestInfo;
  versions: string[];
  actionLabel: string;
  pending: boolean;
  progress: OptimumProgress | null;
  showCancelling: boolean;
  onCancel: () => void;
  onInstall: (version: string | undefined) => void;
}) {
  const { t } = useTranslation();
  const [version, setVersion] = useState(LATEST);
  const phaseLabel = (phase: OptimumProgressPhase) => t(`versions.optimum.phase.${phase}`);
  const chosen = version === LATEST ? manifest.optimumVersion : version;
  return (
    <>
      <OptimumVersionSelect
        latestVersion={manifest.optimumVersion}
        value={version}
        versions={versions}
        onValueChange={setVersion}
      />

      <div className="bg-muted/40 grid gap-1 border p-3">
        <span className="font-mono text-xs font-medium">
          {t("versions.optimum.sheet.summary", { version: chosen, base })}
        </span>
        <span className="text-muted-foreground text-[11px]">
          {t("versions.optimum.sheet.copyNote")}
        </span>
      </div>

      {pending && (
        <div className="grid gap-2">
          <p className="text-xs">
            {progress ? phaseLabel(progress.phase) : t("versions.optimum.phase.manifest")}
          </p>
          <Progress value={progress?.progress ?? 0} />
        </div>
      )}

      <SheetFooter className="p-0">
        {pending ? (
          <Button variant="outline" disabled={showCancelling} onClick={onCancel}>
            {showCancelling && <Loader2 className="animate-spin" />}
            {t("common.actions.cancel")}
          </Button>
        ) : (
          <Button
            variant="accent-primary"
            onClick={() => onInstall(version === LATEST ? undefined : version)}
          >
            {actionLabel}
          </Button>
        )}
      </SheetFooter>
    </>
  );
}

/**
 * Installs (or updates) Optimum for one game version.
 *
 * Optimum is a client fork that patches a game folder, and Story Forge versions
 * are shared by profiles, so the Rust side copies the version to
 * `<version>+optimum` and patches the copy. The sheet only reports; the copy is
 * named in the description so nothing about that is a surprise.
 */
export function OptimumInstallSheet({
  baseVersion,
  open,
  onOpenChange,
}: {
  baseVersion: string | null;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const { t } = useTranslation();
  const base = baseVersion ?? "";
  const { data: status, isPending, refetch, isFetching } = useOptimumStatus(open && !!baseVersion);
  const { data: versions } = useInstalledVersions();
  const { data: available } = useOptimumVersions(open && !!baseVersion);
  const install = useInstallOptimum();
  const [cancelling, setCancelling] = useState(false);

  const installedBuild = (versions ?? []).find((v) => v.name === optimumVersionName(base));
  const isUpdate = !!installedBuild;
  const pending = install.isPending;
  const showCancelling = cancelling && pending;

  const manifest = status?.manifest ?? null;
  const supported = !!manifest && manifest.supportedGameVersions.includes(base);
  const actionLabel = t(isUpdate ? "versions.optimum.update" : "versions.optimum.install");

  let body;
  if (isPending) {
    body = <ManifestSkeleton />;
  } else if (!status?.platformSupported) {
    body = <UnsupportedSystemBody />;
  } else if (status.reason || !manifest) {
    body = <ManifestUnavailableBody isFetching={isFetching} onRetry={() => void refetch()} />;
  } else if (!supported) {
    body = <NoBuildBody base={base} />;
  } else {
    body = (
      <ReadyBody
        base={base}
        manifest={manifest}
        versions={available ?? []}
        actionLabel={actionLabel}
        pending={pending}
        progress={install.progress}
        showCancelling={showCancelling}
        onCancel={() => {
          setCancelling(true);
          install.cancel();
        }}
        onInstall={(optimumVersion) => {
          setCancelling(false);
          install.mutate(
            { baseVersion: base, optimumVersion },
            {
              onSuccess: () => {
                onOpenChange(false);
                install.reset();
              },
            },
          );
        }}
      />
    );
  }

  return (
    <Sheet
      open={open}
      onOpenChange={(next) => {
        if (!pending) onOpenChange(next);
      }}
    >
      <SheetContent side="right" className="w-full gap-0 p-0 sm:max-w-md">
        <SheetHeader className="border-b">
          <SheetTitle>{actionLabel}</SheetTitle>
          <SheetDescription>
            {t("versions.optimum.sheet.description", { version: base })}
          </SheetDescription>
        </SheetHeader>

        <div className="grid gap-4 p-4">{body}</div>
      </SheetContent>
    </Sheet>
  );
}
