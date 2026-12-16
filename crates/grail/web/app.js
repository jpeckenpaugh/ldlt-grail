(function () {
  "use strict";

  var state = {
    index: null,
    repo: "",
    resolution: "7d",
    mode: "settled",
    timeline: null,
    current: null,
    asOf: null,
    requestId: 0,
    minTs: 0,
    maxTs: 1,
  };

  function $(id) {
    return document.getElementById(id);
  }

  function text(id, value) {
    var el = $(id);
    if (el) el.textContent = value == null || value === "" ? "—" : String(value);
  }

  function esc(value) {
    return String(value == null ? "" : value)
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;")
      .replace(/'/g, "&#39;");
  }

  function getJson(url) {
    return fetch(url, { headers: { Accept: "application/json" } }).then(function (res) {
      return res.text().then(function (body) {
        var data = null;
        try {
          data = body ? JSON.parse(body) : null;
        } catch (err) {
          data = null;
        }
        if (!res.ok) {
          var message = data && (data.error || data.message);
          throw new Error(message || ("HTTP " + res.status));
        }
        return data;
      });
    });
  }

  function repoQuery() {
    return state.repo ? "&repo=" + encodeURIComponent(state.repo) : "";
  }

  function fmtIso(iso) {
    return iso ? String(iso).replace("T", " ").replace("Z", " UTC") : "—";
  }

  function shortSha(sha) {
    return sha ? String(sha).slice(0, 8) : "—";
  }

  function renderOverview(index) {
    state.index = index;
    text("ov-repo", index.repo);
    text("ov-path", index.path);
    text("ov-horizon", fmtIso(index.horizon));
    text("ov-ref", index.ref ? index.ref + (index.head_sha ? " @ " + shortSha(index.head_sha) : "") : "—");
    text("ov-commits", index.commit_count != null ? index.commit_count : index.revision_count);

    var badges = [];
    if (index.shallow) {
      badges.push('<span class="badge warn">shallow history</span>');
    } else if (!index.empty) {
      badges.push('<span class="badge ok">full ancestry</span>');
    }
    if (index.empty) {
      badges.push('<span class="badge danger">empty repository</span>');
    }
    if (index.head_sha) {
      badges.push('<span class="badge">HEAD ' + esc(shortSha(index.head_sha)) + "</span>");
    }
    $("repo-badges").innerHTML = badges.join("");

    var flags = [];
    flags.push(index.shallow ? "shallow" : "complete ancestry");
    flags.push(index.empty ? "empty" : "commits present");
    text("ov-flags", flags.join(" · "));

    var coverage = index.coverage || {};
    var total = coverage.total_anchors != null ? coverage.total_anchors : 0;
    var measured = coverage.measured_anchors != null ? coverage.measured_anchors : 0;
    var pct = total > 0 ? Math.round((measured / total) * 100) : 0;
    var byRes = coverage.by_resolution || {};
    var resCoverage = byRes[state.resolution];
    var summary = measured + " / " + total + " anchors measured (" + pct + "%)";
    if (resCoverage) {
      summary += " · " + state.resolution + ": " +
        (resCoverage.measured_anchors || 0) + "/" + (resCoverage.anchors || 0);
    }
    text("coverage-summary", summary);
    $("coverage-fill").style.width = pct + "%";
    $("coverage-meter").setAttribute("aria-valuenow", String(pct));
    text(
      "coverage-note",
      coverage.measured
        ? "Structural measurements are present for part or all of the timeline."
        : "No structural measurements are recorded in this index. Missing data is unknown, not zero; unmeasured anchors are shown as gaps."
    );

    var repositories = index.repositories || [];
    var select = $("repo-select");
    if (repositories.length > 1) {
      $("repo-field").hidden = false;
      select.innerHTML = repositories
        .map(function (r) {
          var selected = r.name === state.repo || r.slug === state.repo ? " selected" : "";
          return '<option value="' + esc(r.name) + '"' + selected + ">" + esc(r.name) + "</option>";
        })
        .join("");
    } else {
      $("repo-field").hidden = true;
    }
  }

  function timelineBounds(index, timeline) {
    var anchors = timeline.anchors || [];
    var revisions = index.revisions || [];
    var min = null;
    var max = null;
    if (anchors.length) {
      min = anchors[0].period_start_ts;
      max = anchors[anchors.length - 1].period_end_ts;
    }
    if (revisions.length) {
      var first = revisions[0].committer_ts;
      var last = revisions[revisions.length - 1].committer_ts;
      if (min == null || first < min) min = first;
      if (max == null || last > max) max = last;
    }
    if (index.horizon_ts != null) {
      if (max == null || index.horizon_ts > max) max = index.horizon_ts;
    }
    if (min == null) min = 0;
    if (max == null || max <= min) max = min + 1;
    return { min: min, max: max };
  }

  function renderTimeline() {
    var timeline = state.timeline;
    var index = state.index || {};
    var anchors = (timeline && timeline.anchors) || [];
    var bursts = (timeline && timeline.bursts) || [];
    var bounds = timelineBounds(index, timeline || {});
    state.minTs = bounds.min;
    state.maxTs = bounds.max;

    var scrubber = $("scrubber");
    scrubber.min = String(state.minTs);
    scrubber.max = String(state.maxTs);
    scrubber.step = "1";
    scrubber.disabled = anchors.length === 0;

    text("scrub-start", timeline && timeline.anchors && timeline.anchors.length ? timeline.anchors[0].period_start : new Date(state.minTs * 1000).toISOString());
    text("scrub-end", index.horizon || new Date(state.maxTs * 1000).toISOString());
    text(
      "timeline-summary",
      timeline
        ? timeline.count + " anchors · " + bursts.length + " bursts @ " + timeline.resolution
        : ""
    );

    var track = $("timeline-track");
    var span = state.maxTs - state.minTs || 1;
    track.innerHTML = anchors
      .map(function (anchor) {
        var left = ((anchor.period_start_ts - state.minTs) / span) * 100;
        var cls = "timeline-marker" + (anchor.measurement_gap ? " gap" : "") + (anchor.is_genesis ? " genesis" : "");
        var title = shortSha(anchor.sha) + " · " + anchor.state + " · " + (anchor.measurement_gap ? "measurement gap" : "measured");
        return (
          '<button type="button" class="' + cls + '" style="left:' + left.toFixed(3) + '%" ' +
          'data-ts="' + anchor.state_ts + '" title="' + esc(title) + '" aria-label="' + esc(title) + '"></button>'
        );
      })
      .join("");

    var list = $("anchor-list");
    if (!anchors.length) {
      list.innerHTML = '<div class="empty-state">No anchors at this resolution (the repository history is empty).</div>';
    } else {
      list.innerHTML = anchors
        .map(function (anchor, i) {
          return (
            '<button type="button" class="anchor-row" data-index="' + i + '">' +
            "<span>" + (anchor.is_genesis ? "★ " : "") + epochDay(anchor.state_ts) + "</span>" +
            '<span><code>' + esc(shortSha(anchor.sha)) + "</code> " +
            '<span class="when">' + esc(anchor.period_start) + " → " + esc(anchor.period_end) + "</span></span>" +
            '<span class="gap-pill">' + (anchor.measurement_gap ? "measurement gap" : "measured") + "</span>" +
            "</button>"
          );
        })
        .join("");
    }

    Array.prototype.forEach.call(track.querySelectorAll(".timeline-marker"), function (btn) {
      btn.addEventListener("click", function () {
        var ts = Number(btn.getAttribute("data-ts"));
        setAsOf(ts);
      });
    });
    Array.prototype.forEach.call(list.querySelectorAll(".anchor-row"), function (btn) {
      btn.addEventListener("click", function () {
        var i = Number(btn.getAttribute("data-index"));
        var anchor = anchors[i];
        if (anchor) setAsOf(anchor.state_ts);
      });
    });

    updateScrubLabel();
    updateSelectionClasses();
  }

  function epochDay(ts) {
    return new Date(ts * 1000).toISOString().slice(0, 10);
  }

  function updateScrubLabel() {
    var asOf = state.asOf;
    if (asOf == null) {
      text("scrub-current", "—");
      return;
    }
    text("scrub-current", new Date(asOf * 1000).toISOString());
  }

  function updateSelectionClasses() {
    var current = state.current;
    var sha = current && current.sha;
    Array.prototype.forEach.call(document.querySelectorAll(".anchor-row"), function (row, i) {
      var anchors = (state.timeline && state.timeline.anchors) || [];
      var anchor = anchors[i];
      var selected = !!(sha && anchor && anchor.sha === sha);
      row.classList.toggle("selected", selected);
    });
    Array.prototype.forEach.call(document.querySelectorAll(".timeline-marker"), function (btn) {
      var ts = Number(btn.getAttribute("data-ts"));
      var selected = !!(current && current.mode === "settled" && ts === current.state_ts);
      btn.classList.toggle("selected", selected);
    });
  }

  function renderDetail(data) {
    state.current = data;
    $("detail-empty").hidden = true;
    $("detail-error").hidden = true;
    $("detail-body").hidden = false;

    text("detail-mode", data.mode + " · " + data.resolution);
    text("d-sha", data.sha);
    text("d-asof", fmtIso(data.as_of));
    text("d-state", fmtIso(data.state));
    text("d-committer", data.committer ? fmtIso(data.committer) : "—");
    text("d-author", data.author ? fmtIso(data.author) : "—");
    if (data.period_start && data.period_end) {
      text("d-period", fmtIso(data.period_start) + " → " + fmtIso(data.period_end));
    } else {
      text("d-period", "exact revision (no settled period)");
    }
    text("d-commits", data.commits != null ? data.commits : "—");

    var parents = data.parents || [];
    $("d-parents").innerHTML = parents.length
      ? parents.map(function (p) { return "<code>" + esc(p) + "</code>"; }).join("")
      : '<span class="muted">root commit (no parents)</span>';

    var gap = $("d-gap");
    if (data.measured) {
      gap.classList.add("measured");
      text("d-gap-title", "Measurement present");
      text("d-gap-text", "A compatible structural measurement is recorded for this revision.");
    } else {
      gap.classList.remove("measured");
      text("d-gap-title", "Measurement gap");
      text("d-gap-text", "No compatible structural measurement is recorded for this anchor; its structure is unknown, not zero.");
    }
    updateSelectionClasses();
  }

  function renderStateError(message) {
    state.current = null;
    $("detail-body").hidden = true;
    $("detail-empty").hidden = true;
    $("detail-error").hidden = false;
    text("detail-error", message);
    updateSelectionClasses();
  }

  function setAsOf(asOf) {
    state.asOf = asOf;
    var scrubber = $("scrubber");
    if (asOf != null) scrubber.value = String(asOf);
    updateScrubLabel();
    fetchState();
  }

  function fetchState() {
    if (state.asOf == null) return;
    var id = ++state.requestId;
    var url =
      "/api/state?as_of=" + encodeURIComponent(String(state.asOf)) +
      "&resolution=" + encodeURIComponent(state.resolution) +
      "&mode=" + encodeURIComponent(state.mode) +
      repoQuery();
    getJson(url)
      .then(function (data) {
        if (id !== state.requestId) return;
        renderDetail(data);
      })
      .catch(function (err) {
        if (id !== state.requestId) return;
        renderStateError(err.message || String(err));
      });
  }

  function loadTimeline(keepAsOf) {
    var url =
      "/api/timeline?resolution=" + encodeURIComponent(state.resolution) + repoQuery();
    return getJson(url)
      .then(function (data) {
        state.timeline = data;
        var anchors = data.anchors || [];
        var defaultAsOf = null;
        if (anchors.length) {
          defaultAsOf = anchors[anchors.length - 1].state_ts;
        } else if (data.horizon_ts != null) {
          defaultAsOf = data.horizon_ts;
        }
        if (!keepAsOf || state.asOf == null) {
          state.asOf = defaultAsOf;
        }
        renderTimeline();
        if (state.asOf != null) {
          $("scrubber").value = String(state.asOf);
          updateScrubLabel();
          fetchState();
        } else {
          renderStateError("No revisions are available in this repository.");
        }
      })
      .catch(function (err) {
        renderStateError(err.message || String(err));
      });
  }

  function loadIndex() {
    return getJson("/api/index" + (state.repo ? "?repo=" + encodeURIComponent(state.repo) : ""))
      .then(function (index) {
        state.repo = index.repo;
        renderOverview(index);
        return loadTimeline(false);
      })
      .catch(function (err) {
        renderStateError(err.message || String(err));
      });
  }

  function bindEvents() {
    $("resolution-select").addEventListener("change", function (e) {
      state.resolution = e.target.value;
      if (state.index) renderOverview(state.index);
      loadTimeline(true);
    });
    $("mode-select").addEventListener("change", function (e) {
      state.mode = e.target.value;
      fetchState();
    });
    $("scrubber").addEventListener("input", function (e) {
      state.asOf = Number(e.target.value);
      updateScrubLabel();
      fetchState();
    });
    $("repo-select").addEventListener("change", function (e) {
      state.repo = e.target.value;
      state.asOf = null;
      state.current = null;
      loadIndex();
    });
  }

  bindEvents();
  loadIndex();
})();
