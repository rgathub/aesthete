(function () {
  // Relative: the page may be under a password's path.
  var SRC = 'live.m3u8';
  var video = document.getElementById('v');
  var controls = document.getElementById('controls');
  var muteButton = document.getElementById('mute');
  var muteIcon = document.getElementById('muteicon');
  var reloading = false;

  function reloadSoon() {
    if (reloading) return;
    reloading = true;
    setTimeout(function () { location.reload(); }, 3000);
  }

  function tryPlay() {
    var p = video.play();
    if (p && p.catch) p.catch(function () {});
  }

  function updateMute() {
    var label = video.muted ? 'Unmute' : 'Mute';
    muteButton.title = label;
    muteButton.setAttribute('aria-label', label);
    muteIcon.setAttribute('d', video.muted ? 'M16 9l6 6M22 9l-6 6'
                                           : 'M15.5 8.5a5 5 0 0 1 0 7M18.5 5.5a9 9 0 0 1 0 13');
  }
  muteButton.addEventListener('click', function () {
    video.muted = !video.muted;
    updateMute();
    tryPlay();
  });
  video.addEventListener('volumechange', updateMute);

  // Full screen covers the whole page, so the buttons stay usable.
  // iPhones only allow it on the video element itself.
  var root = document.documentElement;
  var fsButton = document.getElementById('fs');
  var fsIcon = document.getElementById('fsicon');
  var enterPage = root.requestFullscreen || root.webkitRequestFullscreen;
  var exitPage = document.exitFullscreen || document.webkitExitFullscreen;
  var pageAllowed = enterPage && (document.fullscreenEnabled || document.webkitFullscreenEnabled);

  function isFullscreen() {
    return !!(document.fullscreenElement || document.webkitFullscreenElement);
  }
  function updateFullscreen() {
    var on = isFullscreen();
    var label = on ? 'Exit full screen' : 'Enter full screen';
    fsButton.title = label;
    fsButton.setAttribute('aria-label', label);
    fsIcon.setAttribute('d', on ? 'M9 3v6H3M21 9h-6V3M15 21v-6h6M3 15h6v6'
                                : 'M3 9V3h6M15 3h6v6M21 15v6h-6M9 21H3v-6');
  }

  if (pageAllowed || video.webkitEnterFullscreen) {
    fsButton.style.display = 'block';
    fsButton.addEventListener('click', function () {
      if (!pageAllowed) {
        // Throws until the stream's metadata has loaded.
        try { video.webkitEnterFullscreen(); } catch (e) {}
        return;
      }
      var p = isFullscreen() ? exitPage.call(document) : enterPage.call(root);
      if (p && p.catch) p.catch(function () {});
    });
    document.addEventListener('fullscreenchange', updateFullscreen);
    document.addEventListener('webkitfullscreenchange', updateFullscreen);
  }

  // Keep the buttons off the picture unless someone is using the screen.
  var idleTimer = null;
  function wake() {
    controls.className = '';
    clearTimeout(idleTimer);
    idleTimer = setTimeout(function () { controls.className = 'idle'; }, 3000);
  }
  ['mousemove', 'mousedown', 'touchstart', 'keydown'].forEach(function (name) {
    document.addEventListener(name, wake);
  });
  wake();

  // A tap that brings the buttons back must not also press the one under it:
  // by the time its click arrives the button is live again. This runs in the
  // capture phase, so it sees the buttons before wake() shows them.
  var wakingTap = false;
  document.addEventListener('touchstart', function () {
    wakingTap = controls.className === 'idle';
  }, true);
  document.addEventListener('click', function (e) {
    if (wakingTap && controls.contains(e.target)) {
      e.preventDefault();
      e.stopPropagation();
    }
    wakingTap = false;
  }, true);

  // The stream is one fixed frame size with black bars around pictures of
  // another shape. On a screen of another shape (a phone held upright) the
  // player adds its own bars too, so zoom until the picture itself fits.
  var SAMPLE_W = 320, SAMPLE_H = 180, BLACK = 10, SAMPLE_MS = 100;
  // Rows above the caption line, which is burned into the bottom 7% or so of
  // the frame (drawtext_caption in source.rs) and is not part of the picture.
  var SCAN_H = 165;
  var sampler = document.createElement('canvas');
  sampler.width = SAMPLE_W;
  sampler.height = SAMPLE_H;
  var sampleCtx = sampler.getContext('2d', { willReadFrequently: true });
  var zoom = 1, pendingZoom = 1;

  // The share of the frame's width and height the picture covers, or null if
  // it is all black. The bars are equal on both sides, so the narrower one
  // counts. A picture that reaches the caption rows has no bar below it.
  function pictureShare() {
    sampleCtx.drawImage(video, 0, 0, SAMPLE_W, SAMPLE_H);
    var px = sampleCtx.getImageData(0, 0, SAMPLE_W, SCAN_H).data;
    var left = SAMPLE_W, right = -1, top = SAMPLE_H, bottom = -1;
    for (var y = 0, i = 0; y < SCAN_H; y++) {
      for (var x = 0; x < SAMPLE_W; x++, i += 4) {
        if (px[i] > BLACK || px[i + 1] > BLACK || px[i + 2] > BLACK) {
          if (x < left) left = x;
          if (x > right) right = x;
          if (y < top) top = y;
          if (y > bottom) bottom = y;
        }
      }
    }
    if (right < 0) return null;
    if (bottom === SCAN_H - 1) bottom = SAMPLE_H - 1;
    return { w: 1 - 2 * Math.min(left, SAMPLE_W - 1 - right) / SAMPLE_W,
             h: 1 - 2 * Math.min(top, SAMPLE_H - 1 - bottom) / SAMPLE_H };
  }
  function setZoom(z) {
    zoom = pendingZoom = z;
    video.style.transform = z > 1 ? 'scale(' + z + ')' : '';
  }
  function fitPicture() {
    var vw = video.videoWidth, vh = video.videoHeight;
    if (!vw || !vh || video.readyState < 2 || document.hidden) return;
    var sx = window.innerWidth / vw, sy = window.innerHeight / vh;
    // Same shape as the stream (TVs, most monitors): nothing to gain.
    if (Math.max(sx, sy) / Math.min(sx, sy) < 1.05) {
      if (zoom !== 1) setZoom(1);
      return;
    }
    var share = pictureShare();
    if (!share) return;
    var z = 1;
    // A picture always fills the frame one way. If neither way is full, this
    // is a dark scene or a message, not bars.
    if (share.w > 0.97 || share.h > 0.97) {
      z = Math.max(1, Math.min(sx / share.w, sy / share.h) / Math.min(sx, sy));
    }
    // Zoom out at once so nothing is cut off; zoom in once two samples agree.
    if (z < zoom) {
      setZoom(z);
    } else if (Math.abs(z - pendingZoom) < 0.02) {
      if (z - zoom >= 0.02) setZoom(z);
    } else {
      pendingZoom = z;
    }
  }
  if (sampleCtx) {
    var failures = 0;
    var fitTimer = setInterval(function () {
      try {
        fitPicture();
        failures = 0;
      } catch (e) {
        // Keep the plain view, and give up if the browser never lets the page
        // read the video.
        setZoom(1);
        if (++failures >= 50) clearInterval(fitTimer);
      }
    }, SAMPLE_MS);
  }

  if (video.canPlayType('application/vnd.apple.mpegurl')) {
    video.src = SRC;
    video.addEventListener('error', reloadSoon);
    var stallTimer = null;
    function stalled() {
      if (stallTimer === null) stallTimer = setTimeout(reloadSoon, 10000);
    }
    function recovered() {
      if (stallTimer !== null) { clearTimeout(stallTimer); stallTimer = null; }
    }
    video.addEventListener('stalled', stalled);
    video.addEventListener('waiting', stalled);
    video.addEventListener('playing', recovered);
    video.addEventListener('timeupdate', recovered);
    video.addEventListener('ended', reloadSoon);
    tryPlay();
  } else if (window.Hls && Hls.isSupported()) {
    var hls = new Hls({ liveSyncDuration: 6 });
    hls.on(Hls.Events.ERROR, function (ev, data) {
      if (data && data.fatal) {
        hls.destroy();
        reloadSoon();
      }
    });
    hls.loadSource(SRC);
    hls.attachMedia(video);
    hls.on(Hls.Events.MANIFEST_PARSED, tryPlay);
  } else {
    reloadSoon();
  }
})();
