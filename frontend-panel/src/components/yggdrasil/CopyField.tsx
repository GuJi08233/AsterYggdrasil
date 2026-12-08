import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { Icon } from "@/components/ui/icon";
import { Input } from "@/components/ui/input";
import { cn } from "@/lib/utils";

type CopyFieldProps = {
	label: string;
	value: string;
	compact?: boolean;
	inputClassName?: string;
};

export function CopyField({
	label,
	value,
	compact = false,
	inputClassName,
}: CopyFieldProps) {
	const { t } = useTranslation();
	const [copied, setCopied] = useState(false);
	const copiedTimerRef = useRef<number | null>(null);

	useEffect(() => {
		return () => {
			if (copiedTimerRef.current !== null) {
				window.clearTimeout(copiedTimerRef.current);
			}
		};
	}, []);

	async function copy() {
		try {
			await navigator.clipboard.writeText(value);
			setCopied(true);
			if (copiedTimerRef.current !== null) {
				window.clearTimeout(copiedTimerRef.current);
			}
			copiedTimerRef.current = window.setTimeout(() => {
				setCopied(false);
				copiedTimerRef.current = null;
			}, 1200);
		} catch {
			toast.error(t("common.copyFailed"));
		}
	}

	return (
		<div className="grid min-w-0 gap-1.5">
			<span className="text-xs font-medium text-muted-foreground">{label}</span>
			<span className="flex min-w-0 max-w-full gap-2">
				<Input
					readOnly
					value={value}
					className={cn(
						compact ? "h-8 font-mono text-xs" : "font-mono text-xs",
						inputClassName,
					)}
				/>
				<Button
					type="button"
					variant="outline"
					size="icon"
					className="shrink-0"
					aria-label={t("common.copy", { label })}
					onClick={() => void copy()}
				>
					<Icon name={copied ? "Check" : "Copy"} className="size-4" />
				</Button>
			</span>
		</div>
	);
}
