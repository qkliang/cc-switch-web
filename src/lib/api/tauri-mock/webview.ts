/**
 * Tauri `@tauri-apps/api/webview` mock for browser/web-server mode.
 * 缩放退化为 CSS zoom（native-shell 的 WebKit 下可接受；纯浏览器同理）。
 */

class WebviewWindowStub {
  get label(): string {
    return "main";
  }

  async setZoom(zoom: number | number[]): Promise<void> {
    try {
      const factor = Array.isArray(zoom) ? zoom[0] ?? 1 : zoom;
      document.documentElement.style.setProperty(
        "zoom",
        String(factor),
      );
    } catch {
      // ignore
    }
  }
}

let currentWebview: WebviewWindowStub | null = null;

export function getCurrentWebview(): WebviewWindowStub {
  if (!currentWebview) {
    currentWebview = new WebviewWindowStub();
  }
  return currentWebview;
}

export function getCurrent() {
  return getCurrentWebview();
}

export function getAll(): WebviewWindowStub[] {
  return [getCurrentWebview()];
}
