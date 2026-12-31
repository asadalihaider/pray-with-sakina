/// The panel is a menu bar popover on a Mac and a small window on Windows,
/// which differ in how it is closed and in what the system draws behind it.
export const isWindows = navigator.userAgent.includes("Windows");

if (isWindows) {
  document.documentElement.dataset.platform = "windows";
}
