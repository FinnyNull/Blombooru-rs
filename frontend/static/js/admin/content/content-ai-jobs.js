// AdminContent AI tagger background jobs list
Object.assign(AdminContent.prototype, {
    _initAITaggerJobsListeners() {
        if (this.aiTaggerJobsListenersBound) return;
        this.aiTaggerJobsListenersBound = true;
        window.addEventListener('aiTaggerJobsUpdated', () => this.loadAITaggerJobs());
        document.addEventListener('visibilitychange', () => {
            if (!document.hidden && this.aiTaggerJobsPollTimer) {
                this.loadAITaggerJobs();
            }
        });
    },

    _updateAITaggerJobsPolling(activeCount) {
        if (this.aiTaggerJobsPollTimer) {
            clearInterval(this.aiTaggerJobsPollTimer);
            this.aiTaggerJobsPollTimer = null;
        }
        if (activeCount > 0) {
            this.aiTaggerJobsPollTimer = setInterval(() => {
                if (!document.hidden) this.loadAITaggerJobs();
            }, 2000);
        }
    },

    _formatJobTime(value) {
        if (!value) return '';
        const date = new Date(value);
        if (isNaN(date.getTime())) return String(value);
        return date.toLocaleString();
    },

    async loadAITaggerJobs() {
        const listEl = document.getElementById('ai-tagger-jobs-list');
        if (!listEl) return;
        this._initAITaggerJobsListeners();
        try {
            const res = await fetch('/api/ai-tagger/jobs');
            if (!res.ok) return;
            const data = await res.json();
            const jobs = Array.isArray(data.jobs) ? data.jobs : [];
            const activeCount = data.active_count || 0;
            const hadActive = Boolean(this._aiTaggerJobsHadActive);
            this._aiTaggerJobsHadActive = activeCount > 0;
            if (hadActive && activeCount === 0 && window.aiTaggerBanner) {
                window.aiTaggerBanner.refresh();
            }
            this.renderAITaggerJobs(jobs);
            this._updateAITaggerJobsPolling(activeCount);
        } catch (e) {
            console.error('Error loading AI tagger background jobs:', e);
        }
    },

    renderAITaggerJobs(jobs) {
        const listEl = document.getElementById('ai-tagger-jobs-list');
        if (!listEl) return;
        listEl.innerHTML = '';
        if (!jobs || jobs.length === 0) {
            const empty = document.createElement('li');
            empty.className = 'bg p-4 border text-xs text-secondary';
            empty.textContent = window.i18n.t('admin.ai_tagger.no_background_jobs');
            listEl.appendChild(empty);
            return;
        }
        const statusBadgeStyles = {
            queued: 'surface text-secondary border',
            running: 'bg-primary primary-text',
            completed: 'bg-success tag-text',
            cancelled: 'surface text-secondary border',
            interrupted: 'bg-warning tag-text',
            failed: 'bg-danger tag-text'
        };
        const barStyles = {
            completed: 'bg-success',
            failed: 'bg-danger',
            interrupted: 'bg-warning',
            cancelled: 'bg-secondary',
            queued: 'bg-primary',
            running: 'bg-primary'
        };
        jobs.forEach(job => {
            const status = job.status || 'queued';
            const snap = job.settings_snapshot || {};
            const modelLabel = snap.model_display_name || snap.model_name || '';
            const total = job.total || 0;
            const processed = job.processed || 0;
            const tagged = job.tagged || 0;
            const skipped = job.skipped || 0;
            const failed = job.failed || 0;
            const pct = total > 0 ? Math.min(100, Math.round((processed / total) * 100)) : 0;
            const isActive = status === 'queued' || status === 'running';
            const canReview = !isActive && (job.has_predictions || tagged > 0);
            const canResume = (status === 'interrupted' || status === 'cancelled' || status === 'failed') && processed < total;

            const li = document.createElement('li');
            li.className = 'bg p-3 sm:p-4 border space-y-2.5';

            const header = document.createElement('div');
            header.className = 'flex flex-wrap items-center justify-between gap-2';
            const left = document.createElement('div');
            left.className = 'flex flex-wrap items-center gap-2 min-w-0';
            const badge = document.createElement('span');
            badge.className = `px-2 py-0.5 text-[11px] font-bold uppercase shrink-0 ${statusBadgeStyles[status] || 'surface text-secondary border'}`;
            badge.textContent = window.i18n.t(`common.${status}`);
            const modelSpan = document.createElement('span');
            modelSpan.className = 'font-bold text-xs break-words min-w-0';
            modelSpan.textContent = modelLabel;
            left.appendChild(badge);
            left.appendChild(modelSpan);
            const timeSpan = document.createElement('span');
            timeSpan.className = 'text-[11px] text-secondary shrink-0';
            timeSpan.textContent = this._formatJobTime(job.finished_at || job.created_at);
            header.appendChild(left);
            header.appendChild(timeSpan);
            li.appendChild(header);

            const track = document.createElement('div');
            track.className = 'w-full surface h-2.5 overflow-hidden border';
            track.setAttribute('role', 'progressbar');
            track.setAttribute('aria-valuemin', '0');
            track.setAttribute('aria-valuemax', '100');
            track.setAttribute('aria-valuenow', String(pct));
            const bar = document.createElement('div');
            bar.className = `h-full ${barStyles[status] || 'bg-primary'} transition-all duration-150`;
            bar.style.width = `${pct}%`;
            track.appendChild(bar);
            li.appendChild(track);

            const stats = document.createElement('div');
            stats.className = 'flex flex-wrap items-center gap-x-3 gap-y-1 text-xs text-secondary';
            const processedEl = document.createElement('span');
            processedEl.textContent = window.i18n.t('bulk_modal.progress.items_processed', { scannedMedia: processed, totalMedia: total });
            stats.appendChild(processedEl);
            const taggedEl = document.createElement('span');
            taggedEl.className = 'text-primary';
            taggedEl.textContent = window.i18n.t('bulk_modal.progress.tagged', { count: tagged });
            stats.appendChild(taggedEl);
            const skippedEl = document.createElement('span');
            skippedEl.textContent = window.i18n.t('bulk_modal.progress.skipped', { count: skipped });
            stats.appendChild(skippedEl);
            if (failed > 0) {
                const failedEl = document.createElement('span');
                failedEl.className = 'text-danger';
                failedEl.textContent = window.i18n.t('upload.progress.failed', { count: failed });
                stats.appendChild(failedEl);
            }
            if (job.current_filename) {
                const fileEl = document.createElement('span');
                fileEl.className = 'truncate';
                fileEl.textContent = job.current_filename;
                stats.appendChild(fileEl);
            }
            li.appendChild(stats);

            if (job.error) {
                const errEl = document.createElement('p');
                errEl.className = 'text-xs text-danger break-words';
                errEl.textContent = window.i18n.t(job.error);
                li.appendChild(errEl);
            }

            const actions = document.createElement('div');
            actions.className = 'flex flex-wrap gap-2 pt-1';
            const makeBtn = (label, cls, onClick) => {
                const b = document.createElement('button');
                b.type = 'button';
                b.className = `${cls} flex-1 sm:flex-none min-h-[36px] sm:min-h-0 px-3 py-1.5 text-xs font-medium cursor-pointer`;
                b.textContent = label;
                b.addEventListener('click', onClick);
                return b;
            };
            if (isActive) {
                actions.appendChild(makeBtn(window.i18n.t('common.cancel'), 'btn-danger', () => this.cancelAITaggerJob(job.id)));
            } else {
                if (canResume) {
                    actions.appendChild(makeBtn(window.i18n.t('common.resume'), 'btn-primary', () => this.resumeAITaggerJob(job.id)));
                }
                if (canReview) {
                    const reviewCls = status === 'completed' ? 'btn-primary' : 'btn';
                    actions.appendChild(makeBtn(window.i18n.t('common.review'), reviewCls, () => this.reviewAITaggerJob(job.id)));
                }
                actions.appendChild(makeBtn(window.i18n.t('common.delete'), 'btn-danger', () => this.deleteAITaggerJob(job.id)));
            }
            li.appendChild(actions);
            listEl.appendChild(li);
        });
    },

    async cancelAITaggerJob(jobId) {
        try {
            await app.apiCall(`/api/ai-tagger/jobs/${encodeURIComponent(jobId)}/cancel`, { method: 'POST' });
            app.showNotification(window.i18n.t('admin.ai_tagger.job_cancelled'), 'info');
            window.dispatchEvent(new CustomEvent('aiTaggerJobsUpdated'));
        } catch (e) {
            app.showNotification(e.message, 'error');
        }
    },

    async resumeAITaggerJob(jobId) {
        try {
            await app.apiCall(`/api/ai-tagger/jobs/${encodeURIComponent(jobId)}/resume`, { method: 'POST' });
            app.showNotification(window.i18n.t('admin.ai_tagger.job_resumed'), 'success');
            window.dispatchEvent(new CustomEvent('aiTaggerJobsUpdated'));
        } catch (e) {
            app.showNotification(e.message, 'error');
        }
    },

    async reviewAITaggerJob(jobId) {
        if (!this.aiTaggerReviewModal) {
            this.aiTaggerReviewModal = new BulkWDTaggerModal({
                onSave: () => {
                    this.loadTagStats?.();
                    this.loadAITaggerJobs();
                }
            });
        }
        await this.aiTaggerReviewModal.reviewJob(jobId);
    },

    async deleteAITaggerJob(jobId) {
        try {
            await app.apiCall(`/api/ai-tagger/jobs/${encodeURIComponent(jobId)}`, { method: 'DELETE' });
            app.showNotification(window.i18n.t('admin.ai_tagger.job_deleted'), 'success');
            window.dispatchEvent(new CustomEvent('aiTaggerJobsUpdated'));
        } catch (e) {
            app.showNotification(e.message, 'error');
        }
    },
});
