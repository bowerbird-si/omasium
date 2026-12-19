// Test the installed engine. The runner supplies locally generated samples.
async function measurePlayback(samples) {
  function run(name, mime, buffers) {
    return new Promise(resolve => {
      const audio = mime.startsWith("audio");
      const media = document.createElement(audio ? "audio" : "video");
      media.muted = true;
      media.preload = "auto";
      document.body.appendChild(media);
      const checks = {};
      let done = false;
      let objectUrl;
      const timer = setTimeout(() => finish("timeout"), 10500);
      const finish = (state, reason) => {
        if (done) return;
        done = true;
        clearTimeout(timer);
        const frames = media.getVideoPlaybackQuality?.().totalVideoFrames || 0;
        resolve({name, mime, state, reason, ...checks, seconds: media.currentTime, frames,
          width: media.videoWidth, code: media.error?.code || 0,
          pipeline: media.error?.message?.match(/(?:DEMUXER|PIPELINE|DECODER)_ERROR_[A-Z_]+/)?.[0],
          mse: typeof MediaSource !== "undefined" && MediaSource.isTypeSupported(mime)});
        media.pause();
        media.removeAttribute("src");
        media.load();
        media.remove();
        if (objectUrl) URL.revokeObjectURL(objectUrl);
      };
      media.onerror = () => finish("error");
      media.onended = () => finish("ended");
      const play = () => media.play().catch(e => finish("rejected", e.name));
      if (!buffers) {
        media.src = name;
        // Playback of a standalone audio track may require a user gesture.
        if (audio) {
          media.onloadeddata = async () => {
            try {
              const data = await (await fetch(name)).arrayBuffer();
              const ctx = new OfflineAudioContext(1, 48000, 48000);
              const decoded = await ctx.decodeAudioData(data);
              finish(decoded.length > 20000 ? "decoded" : "empty");
            } catch (e) { finish("error", e.name); }
          };
          media.load();
        } else if (name.startsWith("seek-")) {
          // Verify actual range responses, an interrupted first pass and
          // uninterrupted replay of the same element without replacing src.
          media.onended = () => {
            if (checks.replayed) return finish("ended");
            checks.replayed = true;
            media.currentTime = 0;
            play();
          };
          media.ontimeupdate = async () => {
            if (done || checks.paused || media.currentTime < 0.15) return;
            media.pause();
            checks.paused = true;
            const at = media.currentTime;
            await new Promise(ok => setTimeout(ok, 120));
            if (done) return;
            if (!media.paused || Math.abs(media.currentTime - at) > 0.05)
              return finish("pause-error");
            media.onseeked = () => {
              media.onseeked = null;
              checks.sought = Math.abs(media.currentTime - 3.25) < 0.15;
              play();
            };
            media.currentTime = 3.25;
          };
          fetch(name, {headers: {Range: "bytes=32-63"}}).then(async response => {
            checks.range_ok = response.status === 206 &&
              /^bytes 32-63\/\d+$/.test(response.headers.get("Content-Range")) &&
              (await response.arrayBuffer()).byteLength === 32;
            if (!done) play();
          }).catch(e => finish("range-error", e.name));
        } else play();
        return;
      }
      try {
        const source = new MediaSource();
        objectUrl = URL.createObjectURL(source);
        source.onsourceopen = async () => {
          try {
            const tracks = buffers.map(([type, file]) => [source.addSourceBuffer(type), file]);
            await Promise.all(tracks.map(async ([buffer, file]) => {
              const data = await (await fetch(file)).arrayBuffer();
              await new Promise((ok, fail) => {
                buffer.onupdateend = ok;
                buffer.onerror = () => fail(new Error("append"));
                buffer.appendBuffer(data);
              });
            }));
            source.endOfStream();
            play();
          } catch (e) { finish("append-error", e.name); }
        };
        media.src = objectUrl;
      } catch (e) { finish("mse-error", e.name); }
    });
  }
  const avc = 'video/mp4; codecs="avc1.42C01E"';
  const aac = 'audio/mp4; codecs="mp4a.40.2"';
  const webm = 'video/webm; codecs="vp9"';
  return Promise.all([...samples.map(([name, mime]) => run(name, mime)),
    run("avc-aac-mse", 'video/mp4; codecs="avc1.42C01E,mp4a.40.2"',
        [[avc, "video-frag.mp4"], [aac, "audio-frag.mp4"]]),
    run("webm-mse", webm, [[webm, "video.webm"]])]);
}
