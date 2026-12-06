(function () {
    function normalize(value) {
        const n = Number(value) || 0;
        return Math.max(0, Math.min(5, Math.round(n * 2) / 2));
    }
    function paint(container, value) {
        const v = normalize(value);
        container.dataset.value = String(v);
        container.querySelectorAll('.star').forEach((el) => {
            const i = Number(el.dataset.value);
            el.classList.remove('filled', 'half');
            if (i <= Math.floor(v)) el.classList.add('filled');
            else if (i - 0.5 === v) el.classList.add('half');
        });
        container.classList.toggle('has-rating', v > 0);
    }
    function valueFromPointer(starEl, clientX) {
        const i = Number(starEl.dataset.value);
        const rect = starEl.getBoundingClientRect();
        const half = clientX < rect.left + rect.width / 2;
        return Math.max(0, Math.min(5, half ? i - 0.5 : i));
    }
    function attach(container, options) {
        const opts = options || {};
        let actual = normalize(opts.value);
        const onChange = typeof opts.onChange === 'function' ? opts.onChange : null;
        paint(container, actual);
        if (opts.readOnly) {
            return { set: (v) => { actual = normalize(v); paint(container, actual); }, get: () => actual };
        }
        const stars = Array.from(container.querySelectorAll('.star'));
        const preview = (v) => paint(container, v);
        const restore = () => paint(container, actual);
        container.addEventListener('mouseleave', restore);
        stars.forEach((star) => {
            star.addEventListener('mouseenter', (e) => preview(valueFromPointer(star, e.clientX)));
            star.addEventListener('mousemove', (e) => preview(valueFromPointer(star, e.clientX)));
            star.addEventListener('click', async (e) => {
                e.preventDefault();
                e.stopPropagation();
                const picked = valueFromPointer(star, e.clientX);
                const previous = actual;
                actual = (picked === actual) ? 0 : picked;
                paint(container, actual);
                if (onChange) {
                    try {
                        await onChange(actual);
                    } catch (err) {
                        actual = previous;
                        paint(container, actual);
                        if (opts.onError) opts.onError(err);
                    }
                }
            });
        });
        const clear = container.querySelector('.star-clear');
        if (clear) {
            clear.addEventListener('click', async (e) => {
                e.preventDefault();
                e.stopPropagation();
                if (actual === 0) return;
                const previous = actual;
                actual = 0;
                paint(container, 0);
                if (onChange) {
                    try {
                        await onChange(0);
                    } catch (err) {
                        actual = previous;
                        paint(container, actual);
                        if (opts.onError) opts.onError(err);
                    }
                }
            });
        }
        return { set: (v) => { actual = normalize(v); paint(container, actual); }, get: () => actual };
    }
    window.StarRating = { attach, normalize, paint };
})();
