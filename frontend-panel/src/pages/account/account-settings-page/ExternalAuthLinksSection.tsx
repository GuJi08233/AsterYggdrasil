import { useCallback, useEffect, useMemo, useReducer, useState } from "react";
import { useTranslation } from "react-i18next";
import { useLocation, useNavigate } from "react-router-dom";
import { toast } from "sonner";
import { AdminOffsetPagination } from "@/components/admin/AdminOffsetPagination";
import { RefreshButton } from "@/components/common/RefreshButton";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
	Dialog,
	DialogContent,
	DialogDescription,
	DialogFooter,
	DialogHeader,
	DialogTitle,
} from "@/components/ui/dialog";
import { Icon } from "@/components/ui/icon";
import { useCursorList } from "@/hooks/useCursorList";
import { externalAuthKindIconPath } from "@/lib/externalAuthProviders";
import { cn } from "@/lib/utils";
import { accountPaths } from "@/router/routePaths";
import { externalAuthService } from "@/services/externalAuthService";
import { formatUnknownError } from "@/services/http";
import type {
	DateTimeIdCursor,
	ExternalAuthLinkInfo,
	ExternalAuthPublicProvider,
} from "@/types/api";

const EXTERNAL_AUTH_LINK_PAGE_SIZE = 20;
const DEVICE_CODE_MIN_POLL_INTERVAL_MS = 1000;

type ExternalAuthLinksState = {
	busyIds: ReadonlySet<number>;
};

type MinecraftDeviceBindingState = {
	providerKey: string;
	providerDisplayName: string;
	deviceCode: string;
	userCode: string;
	verificationUri: string;
	expiresIn: number;
	expiresAt: number;
	intervalMs: number;
};

type ExternalAuthLinksAction =
	| { type: "set_busy_id"; value: number }
	| { type: "clear_busy_id"; value: number };

const externalAuthLinksInitialState: ExternalAuthLinksState = {
	busyIds: new Set(),
};

function externalAuthLinksReducer(
	state: ExternalAuthLinksState,
	action: ExternalAuthLinksAction,
): ExternalAuthLinksState {
	switch (action.type) {
		case "set_busy_id": {
			// Tracked per id: a second unbind must not re-enable the first
			// row's button while its request is still in flight.
			if (state.busyIds.has(action.value)) return state;
			const busyIds = new Set(state.busyIds);
			busyIds.add(action.value);
			return { ...state, busyIds };
		}
		case "clear_busy_id": {
			const busyIds = new Set(state.busyIds);
			busyIds.delete(action.value);
			return { ...state, busyIds };
		}
	}
}

function getMinecraftBindingRedirectState(search: string) {
	const params = new URLSearchParams(search);
	const status = params.get("minecraft_binding");
	if (status !== "success" && status !== "error") return null;
	return {
		code: params.get("code"),
		profileCreated: params.get("profile_created") === "true",
		status,
	};
}

function clearMinecraftBindingRedirectSearch(search: string) {
	const params = new URLSearchParams(search);
	for (const key of [
		"minecraft_binding",
		"profile_uuid",
		"profile_created",
		"code",
	]) {
		params.delete(key);
	}
	const next = params.toString();
	return next ? `?${next}` : "";
}

export function ExternalAuthLinksSection() {
	const { t } = useTranslation();
	const location = useLocation();
	const navigate = useNavigate();
	const [state, dispatch] = useReducer(
		externalAuthLinksReducer,
		externalAuthLinksInitialState,
	);
	const [bindingProviders, setBindingProviders] = useState<
		ExternalAuthPublicProvider[]
	>([]);
	const [bindingLoading, setBindingLoading] = useState(false);
	const [bindingBusyKey, setBindingBusyKey] = useState<string | null>(null);
	const [deviceBinding, setDeviceBinding] =
		useState<MinecraftDeviceBindingState | null>(null);
	const [devicePolling, setDevicePolling] = useState(false);
	const { busyIds } = state;

	const loadLinkPage = useCallback(
		async ({ cursor }: { cursor: DateTimeIdCursor | null }) => {
			const page = await externalAuthService.listLinksPage({
				limit: EXTERNAL_AUTH_LINK_PAGE_SIZE,
				after_created_at: cursor?.value,
				after_id: cursor?.id,
			});
			return {
				items: page.items,
				nextCursor: page.next_cursor ?? null,
				total: page.total,
			};
		},
		[],
	);
	const list = useCursorList<ExternalAuthLinkInfo, DateTimeIdCursor>({
		deps: [],
		loadPage: loadLinkPage,
		onError: (error: unknown) => toast.error(formatUnknownError(error)),
	});
	const { loading, reload, total: linkTotal } = list;
	const links = list.items;
	const hasLinkedMicrosoft = useMemo(
		() => links.some((link) => link.provider_kind === "microsoft"),
		[links],
	);

	useEffect(() => {
		const redirectState = getMinecraftBindingRedirectState(location.search);
		if (!redirectState) return;
		if (redirectState.status === "success") {
			toast.success(
				redirectState.profileCreated
					? t("personalSettings.minecraftBindingSucceededCreated")
					: t("personalSettings.minecraftBindingSucceededExisting"),
			);
			void reload();
		} else {
			toast.error(
				redirectState.code
					? t(`errors.${redirectState.code.replaceAll(".", "_")}`, {
							defaultValue: t("personalSettings.minecraftBindingFailed"),
						})
					: t("personalSettings.minecraftBindingFailed"),
			);
		}
		navigate(
			`${location.pathname}${clearMinecraftBindingRedirectSearch(location.search)}${location.hash}`,
			{ replace: true },
		);
	}, [location.hash, location.pathname, location.search, navigate, reload, t]);

	useEffect(() => {
		const controller = new AbortController();
		setBindingLoading(true);
		externalAuthService
			.listMinecraftBindingProvidersByKindPage(
				"microsoft",
				{ limit: 20 },
				controller.signal,
			)
			.then((page) => setBindingProviders(page.items))
			.catch((error) => {
				if (!controller.signal.aborted) {
					toast.error(formatUnknownError(error));
				}
			})
			.finally(() => {
				if (!controller.signal.aborted) {
					setBindingLoading(false);
				}
			});
		return () => controller.abort();
	}, []);

	useEffect(() => {
		if (!deviceBinding) return;

		let cancelled = false;
		let timeoutId: ReturnType<typeof setTimeout> | null = null;

		async function poll() {
			if (!deviceBinding || cancelled) return;
			if (Date.now() >= deviceBinding.expiresAt) {
				toast.error(t("personalSettings.minecraftBindingDeviceExpired"));
				setDeviceBinding(null);
				setBindingBusyKey(null);
				return;
			}

			setDevicePolling(true);
			try {
				const result = await externalAuthService.checkMinecraftDeviceCode({
					device_code: deviceBinding.deviceCode,
				});
				if (cancelled) return;
				if (result.status === "completed") {
					setDeviceBinding(null);
					setBindingBusyKey(null);
					setDevicePolling(false);
					toast.success(
						result.profile_created
							? t("personalSettings.minecraftBindingSucceededCreated")
							: t("personalSettings.minecraftBindingSucceededExisting"),
					);
					await reload();
					return;
				}
			} catch (error) {
				if (!cancelled) {
					toast.error(formatUnknownError(error));
					setDeviceBinding(null);
					setBindingBusyKey(null);
				}
				return;
			} finally {
				if (!cancelled) {
					setDevicePolling(false);
				}
			}

			timeoutId = setTimeout(poll, deviceBinding.intervalMs);
		}

		timeoutId = setTimeout(poll, deviceBinding.intervalMs);
		return () => {
			cancelled = true;
			if (timeoutId) {
				clearTimeout(timeoutId);
			}
		};
	}, [deviceBinding, reload, t]);

	async function unlink(link: ExternalAuthLinkInfo) {
		if (link.allow_unlink === false) return;
		dispatch({ type: "set_busy_id", value: link.id });
		try {
			await externalAuthService.deleteLink(link.id);
			await reload();
			toast.success(t("personalSettings.externalAuthUnlinked"));
		} catch (error) {
			toast.error(formatUnknownError(error));
		} finally {
			dispatch({ type: "clear_busy_id", value: link.id });
		}
	}

	async function startMinecraftBinding(provider: ExternalAuthPublicProvider) {
		setBindingBusyKey(provider.key);
		try {
			const response = await externalAuthService.startMinecraftBinding(
				provider.kind,
				provider.key,
				{ return_path: accountPaths.settings },
			);
			if (
				response.device_code &&
				response.user_code &&
				response.verification_uri
			) {
				const expiresIn = Math.max(response.expires_in ?? 900, 1);
				const intervalMs =
					Math.max(
						response.interval ?? 5,
						DEVICE_CODE_MIN_POLL_INTERVAL_MS / 1000,
					) * 1000;
				setDeviceBinding({
					providerKey: provider.key,
					providerDisplayName: provider.display_name,
					deviceCode: response.device_code,
					userCode: response.user_code,
					verificationUri: response.verification_uri,
					expiresIn,
					expiresAt: Date.now() + expiresIn * 1000,
					intervalMs,
				});
				return;
			}
			window.location.assign(response.authorization_url);
		} catch (error) {
			toast.error(formatUnknownError(error));
			setBindingBusyKey(null);
		}
	}

	function cancelDeviceBinding() {
		setDeviceBinding(null);
		setBindingBusyKey(null);
		setDevicePolling(false);
	}

	return (
		<>
			<div className="rounded-lg border border-border/70 bg-background/55 dark:border-white/10 dark:bg-input/10">
				<div className="flex flex-col gap-3 border-b border-border/70 px-4 py-4 sm:flex-row sm:items-center sm:justify-between dark:border-white/10">
					<div>
						<h3 className="text-sm font-semibold">
							{t("personalSettings.externalAuthTitle")}
						</h3>
						<p className="mt-1 text-xs leading-5 text-muted-foreground">
							{t("personalSettings.externalAuthDescription")}
						</p>
					</div>
					<RefreshButton loading={loading} onClick={() => void reload()} />
				</div>

				{bindingProviders.length > 0 ? (
					<div className="flex flex-col gap-3 border-b border-border/70 px-4 py-3 sm:flex-row sm:items-center sm:justify-between dark:border-white/10">
						<div className="min-w-0 text-sm font-semibold">
							{t("personalSettings.minecraftBindingTitle")}
						</div>
						<div className="flex flex-wrap gap-2 sm:justify-end">
							{bindingProviders.map((provider) => {
								const linked = hasLinkedMicrosoft;
								const busy = bindingBusyKey === provider.key;
								return (
									<Button
										key={provider.key}
										type="button"
										variant={linked ? "outline" : "default"}
										size="sm"
										disabled={
											bindingLoading || bindingBusyKey !== null || linked
										}
										onClick={() => void startMinecraftBinding(provider)}
									>
										<Icon
											name={
												busy ? "Spinner" : linked ? "Check" : "ArrowSquareOut"
											}
											className={cn("mr-2 size-4", busy && "animate-spin")}
										/>
										{linked
											? t("personalSettings.minecraftBindingBound")
											: t("personalSettings.minecraftBindingStart", {
													provider: provider.display_name,
												})}
									</Button>
								);
							})}
						</div>
					</div>
				) : null}

				<div className="divide-y divide-border/70 dark:divide-white/10">
					{loading ? (
						<div className="px-4 py-6 text-sm text-muted-foreground">
							{t("common.loading")}
						</div>
					) : links.length === 0 ? (
						<div className="px-4 py-6 text-sm text-muted-foreground">
							{t("personalSettings.externalAuthEmpty")}
						</div>
					) : (
						links.map((link) => {
							const allowUnlink = link.allow_unlink !== false;
							return (
								<div
									key={link.id}
									className="grid gap-3 px-4 py-4 sm:grid-cols-[minmax(0,1fr)_auto] sm:items-center"
								>
									<div className="flex min-w-0 items-center gap-3">
										<img
											src={
												link.provider_icon_url ||
												externalAuthKindIconPath(link.provider_kind)
											}
											alt=""
											className="size-8 rounded-md border border-border/70 bg-background object-contain p-1 dark:border-white/10"
										/>
										<div className="min-w-0">
											<div className="truncate text-sm font-semibold">
												{link.provider_display_name}
											</div>
											<div className="mt-1 truncate text-xs text-muted-foreground">
												{link.email_snapshot ||
													link.display_name_snapshot ||
													link.subject}
											</div>
										</div>
									</div>
									<div className="flex flex-wrap items-center gap-2 sm:justify-end">
										<Badge variant="outline" className="rounded-md">
											{link.provider_kind}
										</Badge>
										{allowUnlink ? null : (
											<Badge variant="secondary" className="rounded-md">
												{t("personalSettings.externalAuthUnlinkDisabled")}
											</Badge>
										)}
										<Button
											type="button"
											size="sm"
											variant="outline"
											disabled={busyIds.has(link.id) || !allowUnlink}
											onClick={() => void unlink(link)}
											className={cn(
												allowUnlink &&
													"border-destructive/35 text-destructive hover:border-destructive/60 hover:bg-destructive/10 hover:text-destructive",
											)}
										>
											<Icon
												name={busyIds.has(link.id) ? "Spinner" : "Trash"}
												className={cn(
													"mr-2 size-4",
													busyIds.has(link.id) && "animate-spin",
												)}
											/>
											{t("personalSettings.externalAuthUnlink")}
										</Button>
									</div>
								</div>
							);
						})
					)}
				</div>
				<AdminOffsetPagination
					currentPage={list.currentPage}
					nextDisabled={list.nextPageDisabled}
					onNext={list.goNext}
					onPageSizeChange={() => {}}
					onPrevious={list.goPrevious}
					pageSize={String(EXTERNAL_AUTH_LINK_PAGE_SIZE)}
					pageSizeOptions={[
						{
							label: t("admin.pagination.pageSizeOption", {
								count: EXTERNAL_AUTH_LINK_PAGE_SIZE,
							}),
							value: String(EXTERNAL_AUTH_LINK_PAGE_SIZE),
						},
					]}
					prevDisabled={list.prevPageDisabled}
					total={linkTotal}
					totalPages={list.totalPages}
				/>
			</div>

			<Dialog
				open={deviceBinding !== null}
				onOpenChange={(open) => {
					if (!open) cancelDeviceBinding();
				}}
			>
				<DialogContent className="sm:max-w-md">
					{deviceBinding ? (
						<>
							<DialogHeader>
								<DialogTitle>
									{t("personalSettings.minecraftBindingDeviceTitle", {
										provider: deviceBinding.providerDisplayName,
									})}
								</DialogTitle>
								<DialogDescription>
									{t("personalSettings.minecraftBindingDeviceDescription")}
								</DialogDescription>
							</DialogHeader>
							<div className="grid gap-4">
								<div className="rounded-md border border-border/70 bg-muted/45 p-4 text-center dark:border-white/10">
									<div className="text-xs font-medium uppercase text-muted-foreground">
										{t("personalSettings.minecraftBindingDeviceCodeLabel")}
									</div>
									<div className="mt-2 break-all font-mono text-2xl font-semibold tracking-normal">
										{deviceBinding.userCode}
									</div>
								</div>
								<div className="text-sm leading-6 text-muted-foreground">
									{t("personalSettings.minecraftBindingDeviceExpires", {
										minutes: Math.ceil(deviceBinding.expiresIn / 60),
									})}
								</div>
								<div className="flex items-center gap-2 text-sm text-muted-foreground">
									<Icon
										name={devicePolling ? "Spinner" : "Clock"}
										className={cn("size-4", devicePolling && "animate-spin")}
									/>
									{t("personalSettings.minecraftBindingDevicePending")}
								</div>
							</div>
							<DialogFooter>
								<Button
									type="button"
									variant="outline"
									onClick={cancelDeviceBinding}
								>
									{t("personalSettings.minecraftBindingDeviceCancel")}
								</Button>
								<Button
									type="button"
									onClick={() =>
										window.open(
											deviceBinding.verificationUri,
											"_blank",
											"noopener,noreferrer",
										)
									}
								>
									<Icon name="ArrowSquareOut" className="mr-2 size-4" />
									{t("personalSettings.minecraftBindingDeviceOpen")}
								</Button>
							</DialogFooter>
						</>
					) : null}
				</DialogContent>
			</Dialog>
		</>
	);
}
