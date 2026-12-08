/* 视频下载器 · 官网交互（无依赖） */
(function () {
  "use strict";

  /* 导航：滚动后加分隔线 */
  var nav = document.getElementById("nav");
  if (nav) {
    var onScroll = function () {
      nav.classList.toggle("is-scrolled", window.scrollY > 8);
    };
    onScroll();
    window.addEventListener("scroll", onScroll, { passive: true });
  }

  /* 移动端菜单 */
  var toggle = document.getElementById("navToggle");
  var links = document.getElementById("navLinks");
  if (toggle && links) {
    toggle.addEventListener("click", function () {
      var open = links.classList.toggle("is-open");
      toggle.setAttribute("aria-expanded", open ? "true" : "false");
    });
    links.addEventListener("click", function (e) {
      if (e.target.closest("a")) {
        links.classList.remove("is-open");
        toggle.setAttribute("aria-expanded", "false");
      }
    });
  }

  /* 界面截图切换 */
  var shotsRoot = document.querySelector("[data-shots]");
  if (shotsRoot) {
    var img = document.getElementById("shotImg");
    var caption = document.getElementById("shotCaption");
    var tabs = shotsRoot.querySelectorAll(".tab");
    var meta = {
      home: "粘贴一条链接，选清晰度并支持循环预览或直接下载；边栏实时显示引擎与代理状态。",
      batch: "支持抖音作者主页全量抓取与多行混排并发入队，按作者自动建目录并支持增量去重。",
      task: "多线程分段并发进度与失败重试控制台，底部可随时展开实时 SYS.LOG 终端流水。",
      manga: "文件夹即一本书，自然排序翻页；支持搜索、收藏、阅读进度与禁漫下载自动入库。",
      converter: "本地媒体处理工坊：WebP 转 MP4、调色板 MP4 转 GIF 与精密时间轴原始帧导出。",
      setting: "7 平台 Cookie / Edge 登录态槽位、下载引擎参数、深浅双色主题与 10 套强调色。"
    };
    var cache = {};

    // 预加载，避免切换时闪白
    Object.keys(meta).forEach(function (key) {
      var pre = new Image();
      pre.src = "assets/shot-" + key + ".png";
      cache[key] = pre;
    });

    tabs.forEach(function (tab) {
      tab.addEventListener("click", function () {
        var key = tab.getAttribute("data-shot");
        if (!key || tab.classList.contains("is-active")) return;
        tabs.forEach(function (t) {
          t.classList.remove("is-active");
          t.setAttribute("aria-selected", "false");
        });
        tab.classList.add("is-active");
        tab.setAttribute("aria-selected", "true");

        var frame = img.closest(".shot-frame");
        frame.classList.add("is-swapping");
        window.setTimeout(function () {
          img.src = "assets/shot-" + key + ".png";
          img.alt = "视频下载器界面预览：" + tab.textContent.trim();
          if (caption && meta[key]) caption.textContent = meta[key];
          frame.classList.remove("is-swapping");
        }, 140);
      });
    });
  }

  /* 年份 */
  var year = document.getElementById("year");
  if (year) year.textContent = String(new Date().getFullYear());
})();
