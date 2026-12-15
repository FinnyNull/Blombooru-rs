(function () {
    function clearPreviewSkeleton(el) {
        const wrap = el.closest('#upm-thumb-wrap');
        if (!wrap) return;
        wrap.style.animation = 'none';
        wrap.style.backgroundImage = 'none';
    }

    function previewLoaded(el) {
        el.style.opacity = '1';
        clearPreviewSkeleton(el);
    }

    function previewFailed(el) {
        el.style.display = 'none';
        clearPreviewSkeleton(el);
    }

    // Capture-phase listeners handle error/load events from dynamically
    // inserted media without relying on CSP-blocked inline event attributes.
    document.addEventListener('error', (event) => {
        const el = event.target;
        if (!(el instanceof Element)) return;
        if (el.matches('img[data-img-fallback]')) {
            if (el.dataset.fallbackApplied === '1') return;
            el.dataset.fallbackApplied = '1';
            el.src = el.dataset.imgFallback;
        } else if (el.matches('[data-error-hide]')) {
            el.style.visibility = 'hidden';
        } else if (el.matches('[data-error-hide-next]')) {
            el.style.display = 'none';
            if (el.nextElementSibling) el.nextElementSibling.style.display = 'flex';
        } else if (el.matches('[data-preview-media]')) {
            previewFailed(el);
        }
    }, true);

    document.addEventListener('load', (event) => {
        const el = event.target;
        if (el instanceof Element && el.matches('[data-preview-media]')) previewLoaded(el);
    }, true);
    document.addEventListener('loadeddata', (event) => {
        const el = event.target;
        if (el instanceof Element && el.matches('[data-preview-media]')) previewLoaded(el);
    }, true);

    document.addEventListener('click', (event) => {
        const el = event.target instanceof Element ? event.target.closest('[data-sim-reset]') : null;
        if (!el) return;
        const input = document.getElementById(`sim-weight-${el.dataset.simReset}`);
        if (input) input.value = input.dataset.simDefault || '';
    });
})();
