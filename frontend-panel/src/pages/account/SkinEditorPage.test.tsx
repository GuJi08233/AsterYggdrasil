import {
	act,
	fireEvent,
	render,
	screen,
	waitFor,
} from "@testing-library/react";
import { createMemoryRouter, RouterProvider } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import SkinEditorPage from "@/pages/account/SkinEditorPage";
import { useFrontendConfigStore } from "@/stores/frontendConfigStore";
import type { MinecraftWardrobeTextureMetadata } from "@/types/api";

const toastMock = vi.hoisted(() => ({
	error: vi.fn(),
	success: vi.fn(),
	warning: vi.fn(),
}));

const yggdrasilServiceMock = vi.hoisted(() => ({
	getWardrobeTexture: vi.fn(),
	replaceWardrobeTextureContent: vi.fn(),
	replaceWardrobeTextureTags: vi.fn(),
	uploadWardrobeTexture: vi.fn(),
}));

const translationMock = vi.hoisted(() => ({
	i18n: { language: "en-US" },
	t: (
		key: string,
		values?: Record<string, string | number | null | undefined>,
	) => {
		const suffix =
			values && Object.keys(values).length > 0
				? ` ${JSON.stringify(values)}`
				: "";
		return `${key}${suffix}`;
	},
}));

vi.mock("react-i18next", () => ({
	useTranslation: () => translationMock,
}));

vi.mock("sonner", () => ({
	toast: toastMock,
}));

vi.mock("@/services/yggdrasilService", async (importOriginal) => {
	const actual =
		await importOriginal<typeof import("@/services/yggdrasilService")>();
	return {
		...actual,
		yggdrasilService: yggdrasilServiceMock,
	};
});

vi.mock("@/components/yggdrasil/MinecraftPreview", () => ({
	MinecraftPreview: ({
		highlight,
		label,
		model,
		playerName,
		pose,
		skinUrl,
	}: {
		highlight?: { face: string; layer: string; part: string } | null;
		label: string;
		model?: string;
		playerName?: string | null;
		pose?: Record<string, number | undefined>;
		skinUrl?: string | null;
	}) => (
		<div data-testid="minecraft-preview">
			<span data-testid="preview-label">{label}</span>
			<span data-testid="preview-name">{playerName}</span>
			<span data-testid="preview-model">{model}</span>
			<span data-testid="preview-url">{skinUrl ?? ""}</span>
			<span data-testid="preview-pose">{JSON.stringify(pose ?? {})}</span>
			<span data-testid="preview-highlight">
				{highlight ? `${highlight.part}:${highlight.face}` : ""}
			</span>
		</div>
	),
}));

type MockImageSpec = {
	error?: boolean;
	height: number;
	pixels?: Uint8ClampedArray;
	width: number;
};

class MockCanvasState {
	height = 0;
	pixels = new Uint8ClampedArray(0);
	width = 0;

	ensureSize(width: number, height: number) {
		if (this.width !== width || this.height !== height) {
			this.width = width;
			this.height = height;
			this.pixels = new Uint8ClampedArray(width * height * 4);
		}
	}
}

function parseRgbStyle(style: string): [number, number, number, number] {
	const match = /rgb\(\s*(\d+)\s*,\s*(\d+)\s*,\s*(\d+)\s*\)/i.exec(style);
	if (match) {
		return [Number(match[1]), Number(match[2]), Number(match[3]), 255];
	}
	return [255, 0, 0, 255];
}

function makeOpaquePixels(
	width: number,
	height: number,
	rgba: [number, number, number, number] = [34, 136, 85, 255],
) {
	const pixels = new Uint8ClampedArray(width * height * 4);
	for (let i = 0; i < width * height; i += 1) {
		const offset = i * 4;
		pixels[offset] = rgba[0];
		pixels[offset + 1] = rgba[1];
		pixels[offset + 2] = rgba[2];
		pixels[offset + 3] = rgba[3];
	}
	return pixels;
}

function installCanvasEnvironment(
	getImageSpec: (src: string) => MockImageSpec,
) {
	const states = new WeakMap<HTMLCanvasElement, MockCanvasState>();
	const contexts = new WeakMap<HTMLCanvasElement, CanvasRenderingContext2D>();
	const imagePixels = new WeakMap<object, MockImageSpec>();
	const capturedPointers = new WeakMap<Element, Set<number>>();

	const getState = (canvas: HTMLCanvasElement) => {
		let state = states.get(canvas);
		if (!state) {
			state = new MockCanvasState();
			states.set(canvas, state);
		}
		state.ensureSize(canvas.width || 64, canvas.height || 64);
		return state;
	};

	const originalGetContext = HTMLCanvasElement.prototype.getContext;
	const originalToBlob = HTMLCanvasElement.prototype.toBlob;
	const originalImage = globalThis.Image;
	const originalCreateObjectURL = URL.createObjectURL;
	const originalRevokeObjectURL = URL.revokeObjectURL;
	const originalRaf = window.requestAnimationFrame;
	const originalCancelRaf = window.cancelAnimationFrame;
	const originalSetPointerCapture = Element.prototype.setPointerCapture;
	const originalHasPointerCapture = Element.prototype.hasPointerCapture;
	const originalReleasePointerCapture = Element.prototype.releasePointerCapture;
	const originalAnchorClick = HTMLAnchorElement.prototype.click;

	let objectUrlCounter = 0;
	const objectUrls = new Map<string, Blob>();
	const clickedDownloads: Array<{ download: string; href: string }> = [];

	URL.createObjectURL = vi.fn((blob: Blob) => {
		objectUrlCounter += 1;
		const url = `blob:skin-test-${objectUrlCounter}`;
		objectUrls.set(url, blob);
		return url;
	});
	URL.revokeObjectURL = vi.fn((url: string) => {
		objectUrls.delete(url);
	});

	window.requestAnimationFrame = vi.fn((callback: FrameRequestCallback) => {
		callback(0);
		return 1;
	});
	window.cancelAnimationFrame = vi.fn();

	Element.prototype.setPointerCapture = vi.fn(function (
		this: Element,
		pointerId: number,
	) {
		let set = capturedPointers.get(this);
		if (!set) {
			set = new Set();
			capturedPointers.set(this, set);
		}
		set.add(pointerId);
	});
	Element.prototype.hasPointerCapture = vi.fn(function (
		this: Element,
		pointerId: number,
	) {
		return capturedPointers.get(this)?.has(pointerId) ?? false;
	});
	Element.prototype.releasePointerCapture = vi.fn(function (
		this: Element,
		pointerId: number,
	) {
		capturedPointers.get(this)?.delete(pointerId);
	});
	HTMLAnchorElement.prototype.click = vi.fn(function (this: HTMLAnchorElement) {
		clickedDownloads.push({ download: this.download, href: this.href });
	});

	class MockImage {
		decoding = "async";
		height = 64;
		onerror: (() => void) | null = null;
		onload: (() => void) | null = null;
		width = 64;

		set src(value: string) {
			const spec = getImageSpec(value);
			this.width = spec.width;
			this.height = spec.height;
			imagePixels.set(this, spec);
			queueMicrotask(() => {
				if (spec.error) {
					this.onerror?.();
				} else {
					this.onload?.();
				}
			});
		}
	}
	globalThis.Image = MockImage as unknown as typeof Image;

	HTMLCanvasElement.prototype.getContext = vi.fn(function (
		this: HTMLCanvasElement,
	) {
		const existing = contexts.get(this);
		if (existing) return existing;

		const canvas = this;
		let fillStyle = "#000000";
		let strokeStyle = "#000000";
		let lineWidth = 1;
		let globalAlpha = 1;
		let imageSmoothingEnabled = true;

		const readSource = (source: unknown) => {
			if (source instanceof HTMLCanvasElement) {
				const st = getState(source);
				return {
					height: st.height,
					pixels: st.pixels,
					width: st.width,
				};
			}
			const spec =
				typeof source === "object" && source !== null
					? imagePixels.get(source)
					: undefined;
			if (spec) {
				return {
					height: spec.height,
					pixels: spec.pixels ?? makeOpaquePixels(spec.width, spec.height),
					width: spec.width,
				};
			}
			return null;
		};

		const ctx = {
			canvas,
			get fillStyle() {
				return fillStyle;
			},
			set fillStyle(value: string) {
				fillStyle = value;
			},
			get strokeStyle() {
				return strokeStyle;
			},
			set strokeStyle(value: string) {
				strokeStyle = value;
			},
			get lineWidth() {
				return lineWidth;
			},
			set lineWidth(value: number) {
				lineWidth = value;
			},
			get globalAlpha() {
				return globalAlpha;
			},
			set globalAlpha(value: number) {
				globalAlpha = value;
			},
			get imageSmoothingEnabled() {
				return imageSmoothingEnabled;
			},
			set imageSmoothingEnabled(value: boolean) {
				imageSmoothingEnabled = value;
			},
			beginPath: vi.fn(),
			clearRect(x: number, y: number, w: number, h: number) {
				const st = getState(canvas);
				const x0 = Math.max(0, Math.floor(x));
				const y0 = Math.max(0, Math.floor(y));
				const x1 = Math.min(st.width, Math.ceil(x + w));
				const y1 = Math.min(st.height, Math.ceil(y + h));
				for (let py = y0; py < y1; py += 1) {
					for (let px = x0; px < x1; px += 1) {
						const offset = (py * st.width + px) * 4;
						st.pixels[offset] = 0;
						st.pixels[offset + 1] = 0;
						st.pixels[offset + 2] = 0;
						st.pixels[offset + 3] = 0;
					}
				}
			},
			drawImage(source: unknown, ...args: number[]) {
				const src = readSource(source);
				if (!src) return;
				const st = getState(canvas);
				const [sx, sy, sw, sh, dx, dy, dw, dh] =
					args.length === 2
						? [
								0,
								0,
								src.width,
								src.height,
								args[0],
								args[1],
								src.width,
								src.height,
							]
						: args.length === 4
							? [
									0,
									0,
									src.width,
									src.height,
									args[0],
									args[1],
									args[2],
									args[3],
								]
							: args;
				const targetW = Math.max(1, Math.round(Math.abs(dw)));
				const targetH = Math.max(1, Math.round(Math.abs(dh)));
				const left = dw < 0 ? dx + dw : dx;
				const top = dh < 0 ? dy + dh : dy;
				const srcCopy = new Uint8ClampedArray(src.pixels);
				for (let oy = 0; oy < targetH; oy += 1) {
					const py = Math.floor(top + oy);
					if (py < 0 || py >= st.height) continue;
					const srcY = Math.min(
						src.height - 1,
						Math.max(0, Math.floor(sy + (oy * sh) / targetH)),
					);
					for (let ox = 0; ox < targetW; ox += 1) {
						const px = Math.floor(left + ox);
						if (px < 0 || px >= st.width) continue;
						const srcX = Math.min(
							src.width - 1,
							Math.max(0, Math.floor(sx + (ox * sw) / targetW)),
						);
						const srcOffset = (srcY * src.width + srcX) * 4;
						const dstOffset = (py * st.width + px) * 4;
						st.pixels[dstOffset] = srcCopy[srcOffset];
						st.pixels[dstOffset + 1] = srcCopy[srcOffset + 1];
						st.pixels[dstOffset + 2] = srcCopy[srcOffset + 2];
						st.pixels[dstOffset + 3] = srcCopy[srcOffset + 3];
					}
				}
			},
			fillRect(x: number, y: number, w: number, h: number) {
				const st = getState(canvas);
				const rgba = parseRgbStyle(fillStyle);
				const x0 = Math.max(0, Math.floor(x));
				const y0 = Math.max(0, Math.floor(y));
				const x1 = Math.min(st.width, Math.ceil(x + w));
				const y1 = Math.min(st.height, Math.ceil(y + h));
				for (let py = y0; py < y1; py += 1) {
					for (let px = x0; px < x1; px += 1) {
						const offset = (py * st.width + px) * 4;
						st.pixels[offset] = rgba[0];
						st.pixels[offset + 1] = rgba[1];
						st.pixels[offset + 2] = rgba[2];
						st.pixels[offset + 3] = rgba[3];
					}
				}
			},
			getImageData(x: number, y: number, w: number, h: number) {
				const st = getState(canvas);
				const data = new Uint8ClampedArray(w * h * 4);
				for (let oy = 0; oy < h; oy += 1) {
					for (let ox = 0; ox < w; ox += 1) {
						const px = x + ox;
						const py = y + oy;
						if (px < 0 || px >= st.width || py < 0 || py >= st.height) continue;
						const srcOffset = (py * st.width + px) * 4;
						const dstOffset = (oy * w + ox) * 4;
						data[dstOffset] = st.pixels[srcOffset];
						data[dstOffset + 1] = st.pixels[srcOffset + 1];
						data[dstOffset + 2] = st.pixels[srcOffset + 2];
						data[dstOffset + 3] = st.pixels[srcOffset + 3];
					}
				}
				return { data, height: h, width: w } as ImageData;
			},
			lineTo: vi.fn(),
			moveTo: vi.fn(),
			putImageData(image: ImageData, dx: number, dy: number) {
				const st = getState(canvas);
				for (let oy = 0; oy < image.height; oy += 1) {
					const py = dy + oy;
					if (py < 0 || py >= st.height) continue;
					for (let ox = 0; ox < image.width; ox += 1) {
						const px = dx + ox;
						if (px < 0 || px >= st.width) continue;
						const srcOffset = (oy * image.width + ox) * 4;
						const dstOffset = (py * st.width + px) * 4;
						st.pixels[dstOffset] = image.data[srcOffset];
						st.pixels[dstOffset + 1] = image.data[srcOffset + 1];
						st.pixels[dstOffset + 2] = image.data[srcOffset + 2];
						st.pixels[dstOffset + 3] = image.data[srcOffset + 3];
					}
				}
			},
			restore: vi.fn(),
			save: vi.fn(),
			scale: vi.fn(),
			stroke: vi.fn(),
			strokeRect: vi.fn(),
		} as unknown as CanvasRenderingContext2D;

		contexts.set(this, ctx);
		return ctx;
	}) as unknown as typeof HTMLCanvasElement.prototype.getContext;

	HTMLCanvasElement.prototype.toBlob = vi.fn(
		(callback: BlobCallback, type = "image/png") => {
			callback(new Blob(["fake-png"], { type }));
		},
	);

	return {
		clickedDownloads,
		restore() {
			HTMLCanvasElement.prototype.getContext = originalGetContext;
			HTMLCanvasElement.prototype.toBlob = originalToBlob;
			globalThis.Image = originalImage;
			URL.createObjectURL = originalCreateObjectURL;
			URL.revokeObjectURL = originalRevokeObjectURL;
			window.requestAnimationFrame = originalRaf;
			window.cancelAnimationFrame = originalCancelRaf;
			Element.prototype.setPointerCapture = originalSetPointerCapture;
			Element.prototype.hasPointerCapture = originalHasPointerCapture;
			Element.prototype.releasePointerCapture = originalReleasePointerCapture;
			HTMLAnchorElement.prototype.click = originalAnchorClick;
		},
	};
}

function textureFixture(
	overrides: Partial<MinecraftWardrobeTextureMetadata> = {},
): MinecraftWardrobeTextureMetadata {
	return {
		created_at: "2026-06-15T00:00:00Z",
		display_name: "Hero Skin",
		file_size: 1024,
		hash: "abcdef0123456789",
		height: 64,
		id: 7,
		library_reviewed_at: "",
		library_status: "private",
		library_submitted_at: "",
		mime_type: "image/png",
		name: "Hero Skin",
		tags: [
			{
				color: "#228855",
				created_at: "2026-06-15T00:00:00Z",
				id: 3,
				name: "Fantasy",
				sort_order: 1,
				updated_at: "2026-06-15T00:00:00Z",
			},
		],
		texture_model: "default",
		texture_source: "local",
		texture_type: "skin",
		updated_at: "2026-06-15T00:00:00Z",
		url: "/api/v1/me/wardrobe/textures/7/image",
		width: 64,
		...overrides,
	};
}

function renderEditor(initialPath = "/app/account/wardrobe/editor/7") {
	const router = createMemoryRouter(
		[
			{
				element: <SkinEditorPage />,
				path: "/app/account/wardrobe/editor/:textureId",
			},
			{
				element: <div data-testid="wardrobe-page">Wardrobe</div>,
				path: "/app/account/wardrobe",
			},
		],
		{ initialEntries: [initialPath] },
	);
	const view = render(<RouterProvider router={router} />);
	return { router, ...view };
}

function getEditorCanvas(container: HTMLElement): HTMLCanvasElement {
	const canvas = container.querySelector("main canvas");
	if (!(canvas instanceof HTMLCanvasElement)) {
		throw new Error("editor canvas not found");
	}
	vi.spyOn(canvas, "getBoundingClientRect").mockReturnValue({
		bottom: 512,
		height: 512,
		left: 0,
		right: 512,
		toJSON: () => ({}),
		top: 0,
		width: 512,
		x: 0,
		y: 0,
	});
	return canvas;
}

describe("SkinEditorPage", () => {
	let canvasEnv: ReturnType<typeof installCanvasEnvironment> | null = null;
	let imageSpecProvider: (src: string) => MockImageSpec;

	beforeEach(() => {
		vi.clearAllMocks();
		imageSpecProvider = () => ({ height: 64, width: 64 });
		canvasEnv = installCanvasEnvironment((src) => imageSpecProvider(src));
		useFrontendConfigStore.setState({
			yggdrasil: {
				allow_cape_upload: true,
				allow_microsoft_profile_texture_override: true,
				allow_profile_name_login: true,
				allow_skin_upload: true,
				max_texture_pixels: 4096 * 4096,
				max_texture_upload_bytes: 4 * 1024 * 1024,
				public_base_urls: ["https://ygg.example.com"],
				server_name: "AsterYggdrasil",
				skin_domains: ["ygg.example.com"],
			},
		});
		vi.spyOn(globalThis, "fetch").mockResolvedValue({
			blob: async () => new Blob(["png"], { type: "image/png" }),
			ok: true,
			status: 200,
		} as Response);
	});

	afterEach(() => {
		canvasEnv?.restore();
		canvasEnv = null;
		vi.restoreAllMocks();
	});

	it("rejects invalid texture IDs and navigates back to wardrobe", async () => {
		const { router } = renderEditor("/app/account/wardrobe/editor/not-a-id");

		expect(
			await screen.findByText("skinEditor.error.invalidTexture"),
		).toBeInTheDocument();
		expect(yggdrasilServiceMock.getWardrobeTexture).not.toHaveBeenCalled();

		fireEvent.click(
			screen.getByRole("button", { name: "skinEditor.backToWardrobe" }),
		);
		await waitFor(() =>
			expect(router.state.location.pathname).toBe("/app/account/wardrobe"),
		);
	});

	it("shows skin-only error for cape textures and load error on HTTP failure", async () => {
		yggdrasilServiceMock.getWardrobeTexture.mockResolvedValueOnce(
			textureFixture({ texture_type: "cape" }),
		);
		renderEditor();

		expect(
			await screen.findByText("skinEditor.error.skinOnly"),
		).toBeInTheDocument();

		yggdrasilServiceMock.getWardrobeTexture.mockResolvedValueOnce(
			textureFixture(),
		);
		vi.spyOn(globalThis, "fetch").mockResolvedValueOnce({
			ok: false,
			status: 500,
		} as Response);
		renderEditor("/app/account/wardrobe/editor/8");

		expect(
			await screen.findByText(/skinEditor\.error\.load/),
		).toBeInTheDocument();
	});

	it("loads a legacy slim skin, renders published library notice, and fetches with same-origin credentials", async () => {
		imageSpecProvider = () => ({ height: 32, width: 64 });
		yggdrasilServiceMock.getWardrobeTexture.mockResolvedValueOnce(
			textureFixture({
				library_status: "published",
				texture_model: "slim",
			}),
		);

		renderEditor();

		expect(await screen.findByText("skinEditor.title")).toBeInTheDocument();
		expect(screen.getByText("skinEditor.saved")).toBeInTheDocument();
		expect(
			screen.getByText("skinEditor.libraryResetNotice"),
		).toBeInTheDocument();
		expect(screen.getByTestId("preview-model")).toHaveTextContent("slim");
		expect(globalThis.fetch).toHaveBeenCalledWith(
			"/api/v1/me/wardrobe/textures/7/image",
			expect.objectContaining({
				cache: "no-store",
				credentials: "same-origin",
			}),
		);
	});

	it("supports brush, eraser, picker, bucket fill, shortcuts, undo/redo, and clear", async () => {
		yggdrasilServiceMock.getWardrobeTexture.mockResolvedValueOnce(
			textureFixture(),
		);
		const { container } = renderEditor();

		expect(await screen.findByText("skinEditor.title")).toBeInTheDocument();
		const canvas = getEditorCanvas(container);

		// Hover head front pixel (8, 8) -> clientX = 68, clientY = 68 (512/64 = 8 px per cell)
		fireEvent.pointerMove(canvas, { clientX: 68, clientY: 68 });
		expect(
			screen.getByRole("status", { name: "skinEditor.coordinates" }),
		).toHaveTextContent("(8, 8)");
		expect(screen.getByTestId("preview-highlight")).toHaveTextContent(
			"head:front",
		);

		// Brush stroke across head front (8, 8) -> (10, 8)
		fireEvent.pointerDown(canvas, {
			button: 0,
			clientX: 68,
			clientY: 68,
			pointerId: 1,
		});
		fireEvent.pointerMove(canvas, {
			clientX: 84,
			clientY: 68,
			pointerId: 1,
		});
		fireEvent.pointerUp(canvas, { pointerId: 1 });
		fireEvent.pointerLeave(canvas);

		expect(screen.getByText("skinEditor.unsaved")).toBeInTheDocument();
		expect(
			screen.getByRole("status", { name: "skinEditor.coordinates" }),
		).toHaveTextContent("—");

		// Undo via Ctrl+Z returns to saved state; Redo via Ctrl+Shift+Z restores unsaved state
		fireEvent.keyDown(window, { ctrlKey: true, key: "z" });
		expect(screen.getByText("skinEditor.saved")).toBeInTheDocument();
		fireEvent.keyDown(window, { ctrlKey: true, key: "z", shiftKey: true });
		expect(screen.getByText("skinEditor.unsaved")).toBeInTheDocument();
		fireEvent.keyDown(window, { ctrlKey: true, key: "z" });
		fireEvent.keyDown(window, { ctrlKey: true, key: "y" });
		expect(screen.getByText("skinEditor.unsaved")).toBeInTheDocument();

		// Picker shortcut (i) samples painted pixel and switches back to brush
		fireEvent.keyDown(window, { key: "i" });
		fireEvent.pointerDown(canvas, {
			button: 0,
			clientX: 68,
			clientY: 68,
			pointerId: 2,
		});
		const colorInput = screen.getByLabelText("skinEditor.color");
		expect(colorInput).toHaveValue("#ef4444");

		// Change color & bucket fill (g)
		fireEvent.change(colorInput, { target: { value: "#3b82f6" } });
		fireEvent.keyDown(window, { key: "g" });
		fireEvent.pointerDown(canvas, {
			button: 0,
			clientX: 68,
			clientY: 68,
			pointerId: 3,
		});

		// Eraser shortcut (e) erases a base pixel -> shows transparentBaseWarning
		fireEvent.keyDown(window, { key: "e" });
		fireEvent.pointerDown(canvas, {
			button: 0,
			clientX: 68,
			clientY: 68,
			pointerId: 4,
		});
		fireEvent.pointerUp(canvas, { pointerId: 4 });
		expect(
			screen.getByText(/skinEditor\.transparentBaseWarning/),
		).toBeInTheDocument();

		// Brush size slider & grid toggle & switch back to brush (b)
		fireEvent.keyDown(window, { key: "b" });
		const brushSizeSlider = screen.getByLabelText(/skinEditor\.brushSize/);
		fireEvent.change(brushSizeSlider, { target: { value: "3" } });
		fireEvent.click(screen.getByRole("button", { name: "skinEditor.grid" }));

		// Clear blank skin and undo it
		fireEvent.click(
			screen.getByRole("button", { name: "skinEditor.newBlank" }),
		);
		fireEvent.click(screen.getByTitle(/skinEditor\.undo/));
		fireEvent.click(screen.getByTitle(/skinEditor\.redo/));
	});

	it("switches layers, toggles overlay visibility, switches arm model, adjusts pose, zooms, and drags minimap", async () => {
		yggdrasilServiceMock.getWardrobeTexture.mockResolvedValueOnce(
			textureFixture(),
		);
		const { container } = renderEditor();
		expect(await screen.findByText("skinEditor.title")).toBeInTheDocument();
		const canvas = getEditorCanvas(container);

		// Select overlay layer, then hide overlay (auto-switches back to base), then show overlay
		fireEvent.click(screen.getByText("skinEditor.layer.overlay"));
		fireEvent.click(
			screen.getByRole("button", { name: "skinEditor.hideOverlay" }),
		);
		expect(
			screen.getByRole("button", { name: "skinEditor.showOverlay" }),
		).toBeInTheDocument();
		fireEvent.click(
			screen.getByRole("button", { name: "skinEditor.showOverlay" }),
		);
		fireEvent.click(screen.getByText("skinEditor.layer.base"));

		// Switch arm model to slim
		fireEvent.click(
			screen.getByRole("button", { name: "skinEditor.model.slim" }),
		);
		expect(screen.getByTestId("preview-model")).toHaveTextContent("slim");
		expect(screen.getByText("skinEditor.unsaved")).toBeInTheDocument();

		// Adjust pose slider & reset pose
		const headPitchSlider = screen.getByLabelText("skinEditor.pose.headPitch");
		fireEvent.change(headPitchSlider, { target: { value: "0.5" } });
		expect(screen.getByTestId("preview-pose")).toHaveTextContent("0.5");
		fireEvent.click(
			screen.getByRole("button", { name: "skinEditor.pose.reset" }),
		);
		expect(screen.getByTestId("preview-pose")).toHaveTextContent("{}");

		// Zoom in, wheel zoom, zoom reset, zoom out
		fireEvent.click(screen.getByRole("button", { name: "skinEditor.zoomIn" }));
		expect(screen.getByRole("button", { name: "125%" })).toBeInTheDocument();
		fireEvent.wheel(canvas, { ctrlKey: true, deltaY: -100 });
		expect(screen.getByRole("button", { name: "150%" })).toBeInTheDocument();
		fireEvent.click(screen.getByRole("button", { name: "skinEditor.zoomOut" }));
		expect(screen.getByRole("button", { name: "125%" })).toBeInTheDocument();

		// Drag minimap
		const miniMapCanvas = container.querySelector("aside canvas");
		const miniMap = miniMapCanvas?.parentElement;
		expect(miniMap).toBeTruthy();
		if (miniMap) {
			vi.spyOn(miniMap, "getBoundingClientRect").mockReturnValue({
				bottom: 100,
				height: 100,
				left: 0,
				right: 100,
				toJSON: () => ({}),
				top: 0,
				width: 100,
				x: 0,
				y: 0,
			});
			fireEvent.pointerDown(miniMap, {
				clientX: 50,
				clientY: 50,
				pointerId: 9,
			});
			fireEvent.pointerMove(miniMap, {
				clientX: 60,
				clientY: 60,
				pointerId: 9,
			});
			fireEvent.pointerUp(miniMap, { pointerId: 9 });
		}

		fireEvent.click(screen.getByRole("button", { name: "125%" }));
		expect(screen.getByRole("button", { name: "100%" })).toBeDisabled();
	});

	it("validates and imports a PNG skin with model-correction toast action", async () => {
		yggdrasilServiceMock.getWardrobeTexture.mockResolvedValueOnce(
			textureFixture(),
		);
		const { container } = renderEditor();
		expect(await screen.findByText("skinEditor.title")).toBeInTheDocument();

		const fileInput = container.querySelector(
			'input[type="file"]',
		) as HTMLInputElement;

		// Non-PNG rejected
		const jpg = new File(["jpg"], "bad.jpg", { type: "image/jpeg" });
		fireEvent.change(fileInput, { target: { files: [jpg] } });
		expect(toastMock.error).toHaveBeenCalledWith("skinEditor.error.pngOnly");

		// Oversized PNG rejected
		const huge = new File([new Uint8Array(5 * 1024 * 1024)], "huge.png", {
			type: "image/png",
		});
		fireEvent.change(fileInput, { target: { files: [huge] } });
		expect(toastMock.error).toHaveBeenCalledWith(
			expect.stringContaining("skinEditor.error.fileSize"),
		);

		// Invalid dimensions rejected
		imageSpecProvider = () => ({ height: 50, width: 50 });
		const badDim = new File(["png"], "bad-dim.png", { type: "image/png" });
		fireEvent.change(fileInput, { target: { files: [badDim] } });
		await waitFor(() =>
			expect(toastMock.error).toHaveBeenCalledWith(
				"skinEditor.error.dimensions",
			),
		);

		// Valid PNG import triggers toast action that flips detected model
		imageSpecProvider = () => ({ height: 64, width: 64 });
		const validPng = new File(["png"], "import.png", { type: "image/png" });
		fireEvent.change(fileInput, { target: { files: [validPng] } });
		await waitFor(() =>
			expect(toastMock.success).toHaveBeenCalledWith(
				expect.stringContaining("skinEditor.importSuccess"),
				expect.objectContaining({
					action: expect.objectContaining({
						onClick: expect.any(Function),
					}),
				}),
			),
		);

		const toastOptions = toastMock.success.mock.calls.at(-1)?.[1] as {
			action: { onClick: () => void };
		};
		act(() => {
			toastOptions.action.onClick();
		});
		expect(toastMock.success).toHaveBeenCalledWith(
			expect.stringContaining("skinEditor.importModelCorrected"),
		);
	});

	it("downloads skin, replaces original, saves as copy without visibility, and guards unsaved navigation", async () => {
		const initial = textureFixture({ name: "My:Hero/Skin" });
		const replaced = textureFixture({
			hash: "replaced-hash",
			name: "My:Hero/Skin",
			texture_model: "slim",
		});
		const copied = textureFixture({
			id: 42,
			name: "My:Hero/Skin (copy)",
			texture_model: "slim",
		});
		yggdrasilServiceMock.getWardrobeTexture
			.mockResolvedValueOnce(initial)
			.mockResolvedValueOnce(copied);
		yggdrasilServiceMock.replaceWardrobeTextureContent.mockResolvedValueOnce(
			replaced,
		);
		yggdrasilServiceMock.uploadWardrobeTexture.mockResolvedValueOnce(copied);
		yggdrasilServiceMock.replaceWardrobeTextureTags.mockRejectedValueOnce(
			new Error("tag_copy_failed"),
		);

		const { router } = renderEditor();
		expect(await screen.findByText("skinEditor.title")).toBeInTheDocument();

		// Download sanitized filename
		fireEvent.click(
			screen.getByRole("button", { name: "skinEditor.download" }),
		);
		await waitFor(() =>
			expect(canvasEnv?.clickedDownloads).toEqual([
				expect.objectContaining({ download: "My-Hero-Skin.png" }),
			]),
		);

		// Make dirty by switching model
		fireEvent.click(
			screen.getByRole("button", { name: "skinEditor.model.slim" }),
		);
		expect(screen.getByText("skinEditor.unsaved")).toBeInTheDocument();

		// beforeunload prevents default while dirty
		const unloadEvent = new Event("beforeunload", { cancelable: true });
		window.dispatchEvent(unloadEvent);
		expect(unloadEvent.defaultPrevented).toBe(true);

		// Navigation while dirty opens leave confirm dialog; cancel stays
		fireEvent.click(
			screen.getByRole("button", { name: "skinEditor.backToWardrobe" }),
		);
		expect(
			await screen.findByText("skinEditor.leaveConfirm.title"),
		).toBeInTheDocument();
		fireEvent.click(
			screen.getByRole("button", { name: "skinEditor.leaveConfirm.stay" }),
		);
		expect(router.state.location.pathname).toBe(
			"/app/account/wardrobe/editor/7",
		);

		// Replace original via confirm dialog
		fireEvent.click(
			screen.getByRole("button", { name: "skinEditor.replaceOriginal" }),
		);
		expect(
			await screen.findByText("skinEditor.replaceConfirm.title"),
		).toBeInTheDocument();
		const confirmButtons = screen.getAllByRole("button", {
			name: "skinEditor.replaceOriginal",
		});
		fireEvent.click(confirmButtons[confirmButtons.length - 1]);

		await waitFor(() =>
			expect(
				yggdrasilServiceMock.replaceWardrobeTextureContent,
			).toHaveBeenCalledWith(
				expect.objectContaining({
					file: expect.any(File),
					model: "slim",
					textureId: 7,
				}),
			),
		);
		expect(toastMock.success).toHaveBeenCalledWith("skinEditor.replaceSuccess");
		expect(screen.getByText("skinEditor.saved")).toBeInTheDocument();

		// Make dirty again and save as copy (verifying no visibility field per #266 + tag warning)
		fireEvent.click(
			screen.getByRole("button", { name: "skinEditor.model.default" }),
		);
		fireEvent.click(
			screen.getByRole("button", { name: "skinEditor.saveCopy" }),
		);

		await waitFor(() =>
			expect(yggdrasilServiceMock.uploadWardrobeTexture).toHaveBeenCalledWith({
				file: expect.any(File),
				model: "default",
				name: 'skinEditor.copyName {"name":"My:Hero/Skin"}',
				textureType: "skin",
			}),
		);
		expect(
			yggdrasilServiceMock.replaceWardrobeTextureTags,
		).toHaveBeenCalledWith(42, { tag_ids: [3] });
		expect(toastMock.warning).toHaveBeenCalledWith(
			"skinEditor.copyTagsWarning",
		);
		expect(toastMock.success).toHaveBeenCalledWith("skinEditor.copySuccess");
		await waitFor(() =>
			expect(router.state.location.pathname).toBe(
				"/app/account/wardrobe/editor/42",
			),
		);
	});
});
