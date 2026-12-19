import { useEffect, useState } from "react";
import { getVersion } from "@tauri-apps/api/app";
import { api, type AboutLink } from "../lib/ipc";

const appIcon = new URL("../../src-tauri/icons/128x128.png", import.meta.url).href;

function About() {
  const [version, setVersion] = useState<string | null>();
  const [linkFailed, setLinkFailed] = useState(false);

  useEffect(() => {
    getVersion().then(setVersion).catch(() => setVersion(null));
  }, []);

  const openLink = (link: AboutLink) => {
    setLinkFailed(false);
    api.openAboutLink(link).catch(() => setLinkFailed(true));
  };

  return (
    <div className="flex h-full items-center justify-center p-4">
      <div className="w-full max-w-sm rounded-[10px] bg-card p-6 text-center">
        <img src={appIcon} alt="" className="mx-auto mb-2 size-20" />
        <h1 className="text-lg font-semibold text-text">MacRDP</h1>
        <div className="mt-0.5 text-xs text-text-muted">
          {version === null ? "无法读取版本" : `版本 ${version ?? "…"}`}
        </div>

        <div className="my-4 border-t border-border" />
        <div className="text-[11px] leading-relaxed text-text-muted">
          Tauri · React · IronRDP<br />
          ScreenCaptureKit · VideoToolbox · OpenH264
        </div>
        <div className="mt-3 flex justify-center gap-4 text-xs text-accent">
          <button className="hover:underline" onClick={() => openLink("repository")}>
            GitHub
          </button>
          <button className="hover:underline" onClick={() => openLink("license")}>
            开源许可
          </button>
        </div>
        {linkFailed && <p role="alert" className="mt-2 text-xs text-red">无法打开浏览器</p>}
      </div>
    </div>
  );
}

export default About;
