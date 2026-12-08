import { useEffect, useRef } from "react";
import { Outlet } from "react-router-dom";
import { AuthRouteFallback } from "@/router/RouteFallback";
import { RouteAccessState } from "@/routes/guards/RouteAccessState";
import { accountPaths } from "@/routes/routePaths";
import { useAuthStore } from "@/stores/authStore";

export function GuestOnlyGate() {
	const hydrate = useAuthStore((state) => state.hydrate);
	const checking = useAuthStore((state) => state.checking);
	const isAuthStale = useAuthStore((state) => state.isAuthStale);
	const isAuthenticated = useAuthStore((state) => state.isAuthenticated);
	const mustChangePassword = useAuthStore(
		(state) => state.user?.must_change_password ?? false,
	);
	const hydratedRef = useRef(false);

	useEffect(() => {
		if (!isAuthenticated && !isAuthStale) {
			hydratedRef.current = false;
			return;
		}
		if (hydratedRef.current) return;
		hydratedRef.current = true;
		void hydrate();
	}, [hydrate, isAuthenticated, isAuthStale]);

	if (checking && isAuthStale) {
		return <AuthRouteFallback />;
	}
	if (isAuthenticated) {
		return (
			<RouteAccessState
				actionHref={
					mustChangePassword
						? accountPaths.forcePasswordChange
						: accountPaths.home
				}
				actionLabelKey={
					mustChangePassword
						? "shell.routeState.forcePasswordChangeAction"
						: "shell.routeState.alreadySignedInAction"
				}
				descriptionKey={
					mustChangePassword
						? "shell.routeState.forcePasswordChangeDescription"
						: "shell.routeState.alreadySignedInDescription"
				}
				icon="Lock"
				titleKey={
					mustChangePassword
						? "shell.routeState.forcePasswordChangeTitle"
						: "shell.routeState.alreadySignedInTitle"
				}
			/>
		);
	}
	return <Outlet />;
}
