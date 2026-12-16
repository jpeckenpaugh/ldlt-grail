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
    staticMode: false,
    staticIndex: null,
    measurements: [],
    graph: null,
    graphRequestId: 0,
    compare: null,
    compareRequestId: 0,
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

  function isoFromTs(ts) {
    if (ts == null || !isFinite(Number(ts))) return null;
    try {
      return new Date(Number(ts) * 1000).toISOString().replace(".000Z", "Z");
    } catch (err) {
      return null;
    }
  }

  function staticRepositories(data) {
    if (!data) return [];
    if (Array.isArray(data.repositories) && data.repositories.length &&
        data.repositories[0] && Array.isArray(data.repositories[0].revisions)) {
      return data.repositories;
    }
    if (Array.isArray(data.revisions)) return [data];
    return Array.isArray(data.repositories) ? data.repositories : [];
  }

  function repoLabel(repo) {
    return (repo && (repo.name || repo.repo)) || "";
  }

  function staticSelectRepo(data, repoName) {
    var repos = staticRepositories(data);
    if (!repos.length) return null;
    if (repoName) {
      for (var i = 0; i < repos.length; i++) {
        var r = repos[i];
        var label = repoLabel(r);
        if (label === repoName || r.slug === repoName || r.path === repoName ||
            (label && label.toLowerCase() === String(repoName).toLowerCase())) {
          return r;
        }
      }
    }
    return repos[0];
  }

  function staticResolutionBlock(repo, resolution) {
    var blocks = (repo && repo.resolutions) || [];
    for (var i = 0; i < blocks.length; i++) {
      if (blocks[i].resolution === resolution) return blocks[i];
    }
    return null;
  }

  function findRevisionById(repo, id, sha) {
    var revisions = (repo && repo.revisions) || [];
    for (var i = 0; i < revisions.length; i++) {
      if (id != null && revisions[i].id === id) return revisions[i];
    }
    for (var j = 0; j < revisions.length; j++) {
      if (sha && revisions[j].sha === sha) return revisions[j];
    }
    return null;
  }

  function staticMeasurements(repo) {
    var raw = (repo && repo.measurements) || [];
    var out = [];
    raw.forEach(function (item) {
      if (!item) return;
      var p = item.provenance || item.measurement || item;
      var key = p.cache_key || item.cache_key || {};
      var sha = item.sha || key.commit_sha || p.sha || "";
      var source = p.source || item.source || "missing";
      var available = item.available != null ? !!item.available :
        (source === "local_build" || source === "verified_publisher");
      var entry = {};
      for (var k in item) {
        if (Object.prototype.hasOwnProperty.call(item, k)) entry[k] = item[k];
      }
      entry.sha = sha;
      entry.short = sha ? String(sha).slice(0, 8) : "";
      entry.source = source;
      entry.available = available;
      entry.measurement_gap = !available;
      entry.provenance = p;
      out.push(entry);
    });
    return out;
  }

  function staticMeasurementForSha(repo, sha) {
    var list = staticMeasurements(repo);
    for (var i = 0; i < list.length; i++) {
      if (list[i].available && sha && list[i].sha &&
          String(list[i].sha).toLowerCase() === String(sha).toLowerCase()) {
        return list[i];
      }
    }
    return null;
  }

  function staticIndexPayload(data, repoName) {
    var repos = staticRepositories(data);
    var repo = staticSelectRepo(data, repoName);
    if (!repo) throw new Error("demo-index.json contains no repositories");
    var revisions = repo.revisions || [];
    var blocks = repo.resolutions || [];
    var byRes = {};
    var resolutions = [];
    var totalAnchors = 0;
    var totalBursts = 0;
    blocks.forEach(function (block) {
      var anchors = block.anchors || [];
      var bursts = block.bursts || [];
      totalAnchors += anchors.length;
      totalBursts += bursts.length;
      resolutions.push({
        resolution: block.resolution,
        seconds: block.seconds || 0,
        anchors: anchors.length,
        bursts: bursts.length,
      });
      byRes[block.resolution] = {
        resolution: block.resolution,
        seconds: block.seconds || 0,
        bursts: bursts.length,
        anchors: anchors.length,
        total_anchors: anchors.length,
        measured_anchors: 0,
        coverage: 0,
        coverage_ratio: 0,
        complete: anchors.length === 0,
      };
    });
    var horizonTs = repo.horizon_ts != null ? repo.horizon_ts : 0;
    var label = repoLabel(repo);
    return {
      schema: data.schema || "grail-index-v1",
      repo: label,
      slug: repo.slug || String(label).toLowerCase(),
      path: repo.path || "",
      head_sha: repo.head_sha || null,
      ref: repo.ref || "HEAD",
      traversal: repo.traversal || "",
      shallow: !!repo.shallow,
      empty: !!repo.empty,
      horizon: repo.horizon || isoFromTs(horizonTs),
      horizon_ts: horizonTs,
      commit_count: revisions.length,
      revision_count: revisions.length,
      resolutions: resolutions,
      revisions: revisions,
      repositories: repos.map(function (r) {
        var rLabel = repoLabel(r);
        return {
          name: rLabel,
          slug: r.slug || String(rLabel).toLowerCase(),
          path: r.path || rLabel,
          horizon: r.horizon || isoFromTs(r.horizon_ts),
          horizon_ts: r.horizon_ts,
          shallow: !!r.shallow,
          empty: !!r.empty,
        };
      }),
      measurements: staticMeasurements(repo),
      coverage: {
        status: "unmeasured",
        measured: false,
        total_revisions: revisions.length,
        measured_revisions: 0,
        total_anchors: totalAnchors,
        anchors_total: totalAnchors,
        total_bursts: totalBursts,
        measured_anchors: 0,
        unmeasured_anchors: totalAnchors,
        coverage: 0,
        by_resolution: byRes,
        note: "Static demo index loaded from ./demo-index.json; unmeasured anchors are reported as gaps.",
      },
    };
  }

  function staticTimelinePayload(data, repoName, resolution) {
    var repo = staticSelectRepo(data, repoName);
    if (!repo) throw new Error("demo-index.json contains no repositories");
    var label = repoLabel(repo);
    var block = staticResolutionBlock(repo, resolution);
    if (!block) {
      throw new Error("demo-index.json has no " + resolution + " resolution for " + label);
    }
    var rawBursts = block.bursts || [];
    var bursts = rawBursts.map(function (b, i) {
      var first = findRevisionById(repo, b.first_revision, b.first_sha);
      var last = findRevisionById(repo, b.last_revision, b.last_sha);
      return {
        index: i,
        started_ts: b.started_ts,
        started: b.started || isoFromTs(b.started_ts),
        ended_ts: b.ended_ts,
        ended: b.ended || isoFromTs(b.ended_ts),
        commit_count: b.commit_count,
        first_revision: b.first_revision,
        last_revision: b.last_revision,
        first_sha: b.first_sha || (first && first.sha) || "",
        last_sha: b.last_sha || (last && last.sha) || "",
      };
    });
    var rawAnchors = block.anchors || [];
    var anchors = rawAnchors.map(function (a, idx) {
      var rev = findRevisionById(repo, a.revision_id, a.sha);
      var burst = bursts[a.burst_index];
      var maxIdx = rawAnchors.length - 1;
      var periodStart = a.period_start_ts != null ? a.period_start_ts : (idx === 0 && rev ? rev.committer_ts : a.state_ts);
      var periodEnd = a.period_end_ts != null ? a.period_end_ts :
        (idx < maxIdx ? rawAnchors[idx + 1].state_ts :
          ((repo.horizon_ts != null && repo.horizon_ts > a.state_ts) ? repo.horizon_ts : a.state_ts + 1));
      return {
        repo: label,
        sha: a.sha || (rev && rev.sha) || "",
        short: String(a.sha || (rev && rev.sha) || "").slice(0, 8),
        revision_id: a.revision_id,
        state: a.state || isoFromTs(a.state_ts),
        state_ts: a.state_ts,
        period_start: a.period_start || isoFromTs(periodStart),
        period_start_ts: periodStart,
        period_end: a.period_end || isoFromTs(periodEnd),
        period_end_ts: periodEnd,
        is_genesis: !!a.is_genesis,
        burst_index: a.burst_index,
        commits: burst ? burst.commit_count : 0,
        author_ts: rev ? rev.author_ts : null,
        author: rev && rev.author ? rev.author : (rev ? isoFromTs(rev.author_ts) : null),
        committer_ts: rev ? rev.committer_ts : null,
        committer: rev && rev.committer ? rev.committer : (rev ? isoFromTs(rev.committer_ts) : null),
        parents: (rev && rev.parents) || [],
        parent_ids: (rev && rev.parent_ids) || [],
        measured: !!staticMeasurementForSha(repo, a.sha || (rev && rev.sha)),
        measurement_gap: !staticMeasurementForSha(repo, a.sha || (rev && rev.sha)),
        measurement: staticMeasurementForSha(repo, a.sha || (rev && rev.sha)),
      };
    });
    return {
      schema: data.schema || "grail-index-v1",
      repo: label,
      slug: repo.slug || String(label).toLowerCase(),
      path: repo.path || "",
      shallow: !!repo.shallow,
      empty: !!repo.empty,
      horizon: repo.horizon || isoFromTs(repo.horizon_ts),
      horizon_ts: repo.horizon_ts,
      resolution: resolution,
      resolution_s: block.seconds || 0,
      count: anchors.length,
      anchors: anchors,
      bursts: bursts,
    };
  }

  function staticOptIso(ts) {
    return ts == null ? null : isoFromTs(ts);
  }

  function staticStatePayload(data, repoName, resolution, mode, asOf) {
    var repo = staticSelectRepo(data, repoName);
    if (!repo) throw new Error("demo-index.json contains no repositories");
    var label = repoLabel(repo);
    var block = staticResolutionBlock(repo, resolution);
    if (!block) {
      throw new Error("demo-index.json has no " + resolution + " resolution for " + label);
    }
    var anchors = block.anchors || [];
    var bursts = block.bursts || [];
    var revisions = ((repo.revisions || []).slice()).sort(function (a, b) {
      return (a.committer_ts - b.committer_ts) || (a.id - b.id);
    });
    var asOfTs = asOf != null ? Number(asOf) : null;
    if (asOfTs == null || !isFinite(asOfTs)) {
      asOfTs = anchors.length ? anchors[anchors.length - 1].state_ts : repo.horizon_ts;
    }
    var sha = null;
    var stateTs = null;
    var periodStart = null;
    var periodEnd = null;
    var isGenesis = false;
    var commits = null;
    var revision = null;
    if (mode === "exact") {
      var best = null;
      revisions.forEach(function (r) {
        if (r.committer_ts <= asOfTs && (
          !best ||
          r.committer_ts > best.committer_ts ||
          (r.committer_ts === best.committer_ts && r.id >= best.id)
        )) {
          best = r;
        }
      });
      if (!best) {
        throw new Error("no exact state for " + label + " at " + isoFromTs(asOfTs) +
          " (resolution " + resolution + ")");
      }
      revision = best;
      sha = best.sha;
      stateTs = best.committer_ts;
    } else {
      var anchor = null;
      for (var i = 0; i < anchors.length; i++) {
        var a = anchors[i];
        var start = a.period_start_ts != null ? a.period_start_ts : a.state_ts;
        var end = a.period_end_ts != null ? a.period_end_ts : a.state_ts + 1;
        if (start <= asOfTs && asOfTs < end) {
          anchor = a;
          periodStart = start;
          periodEnd = end;
          break;
        }
      }
      if (!anchor) {
        throw new Error("no settled state for " + label + " at " + isoFromTs(asOfTs) +
          " (resolution " + resolution + ")");
      }
      revision = findRevisionById(repo, anchor.revision_id, anchor.sha);
      sha = anchor.sha || (revision && revision.sha) || "";
      stateTs = anchor.state_ts;
      isGenesis = !!anchor.is_genesis;
      var burst = bursts[anchor.burst_index];
      commits = burst ? burst.commit_count : null;
    }
    return {
      schema: data.schema || "grail-index-v1",
      repo: label,
      slug: repo.slug || String(label).toLowerCase(),
      path: repo.path || "",
      shallow: !!repo.shallow,
      empty: !!repo.empty,
      as_of: isoFromTs(asOfTs),
      as_of_ts: asOfTs,
      resolution: resolution,
      resolution_s: block.seconds || 0,
      mode: mode === "exact" ? "exact" : "settled",
      sha: sha || "",
      short: String(sha || "").slice(0, 8),
      revision_id: revision ? revision.id : null,
      state: isoFromTs(stateTs),
      state_ts: stateTs,
      committer: revision && revision.committer ? revision.committer :
        (revision ? isoFromTs(revision.committer_ts) : null),
      committer_ts: revision ? revision.committer_ts : null,
      author: revision && revision.author ? revision.author :
        (revision ? isoFromTs(revision.author_ts) : null),
      author_ts: revision ? revision.author_ts : null,
      parents: (revision && revision.parents) || [],
      parent_ids: (revision && revision.parent_ids) || [],
      period_start: staticOptIso(periodStart),
      period_start_ts: periodStart,
      period_end: staticOptIso(periodEnd),
      period_end_ts: periodEnd,
      is_genesis: isGenesis,
      commits: commits,
      measured: !!staticMeasurementForSha(repo, sha),
      measurement_gap: !staticMeasurementForSha(repo, sha),
      measurement: staticMeasurementForSha(repo, sha),
    };
  }

  function staticGraphPayload(data, repoName, sha, resolution, mode, asOf) {
    var repo = staticSelectRepo(data, repoName);
    if (!repo) throw new Error("demo-index.json contains no repositories");
    var measurement = staticMeasurementForSha(repo, sha);
    if (!measurement) {
      return {
        schema: "gfy-graph-v1",
        repo: repoLabel(repo),
        sha: sha || "",
        short: shortSha(sha),
        measured: false,
        measurement_gap: true,
        status: "missing",
        digest: null,
        artifact_digest: null,
        reason: "No compatible structural measurement is recorded for this revision in the static demo index.",
        provenance: null,
        measurement: null,
        counts: null,
        stats: null,
        metrics: null,
        communities: [],
        nodes: [],
        edges: [],
        graph: null,
        resolution: resolution,
        mode: mode,
        as_of: asOf,
        message: "No compatible structural measurement is recorded for this revision; counts are unknown, not zero.",
      };
    }
    var graph = measurement.graph || (measurement.artifact && measurement.artifact.graph) || null;
    if (!graph) {
      return {
        schema: "gfy-graph-v1",
        repo: repoLabel(repo),
        sha: sha || measurement.sha || "",
        short: shortSha(sha || measurement.sha),
        measured: false,
        measurement_gap: true,
        status: "artifact_unavailable",
        digest: measurement.digest || null,
        artifact_digest: measurement.digest || null,
        reason: "The static demo index does not embed graph bytes for this measurement.",
        provenance: measurement.provenance || measurement,
        measurement: null,
        counts: null,
        stats: null,
        metrics: null,
        communities: [],
        nodes: [],
        edges: [],
        graph: null,
        resolution: resolution,
        mode: mode,
        as_of: asOf,
        message: "Graph bytes are not embedded in the static demo index.",
      };
    }
    var payload = {};
    for (var k in graph) {
      if (Object.prototype.hasOwnProperty.call(graph, k)) payload[k] = graph[k];
    }
    payload.schema = "gfy-graph-v1";
    payload.repo = repoLabel(repo);
    payload.sha = sha || measurement.sha || "";
    payload.short = shortSha(payload.sha);
    payload.measured = true;
    payload.measurement_gap = false;
    payload.digest = measurement.digest || measurement.artifact_digest || null;
    payload.artifact_digest = payload.digest;
    payload.source = measurement.source || "local_build";
    payload.verified = !!(measurement.provenance && measurement.provenance.verified);
    payload.provenance = measurement.provenance || measurement;
    payload.metrics = measurement.metrics || null;
    payload.stats = graph.counts || null;
    payload.resolution = resolution;
    payload.mode = mode;
    payload.as_of = asOf;
    return payload;
  }

  function staticComparePayload(data, repoName, baseToken, targetToken) {
    var repo = staticSelectRepo(data, repoName);
    if (!repo) throw new Error("demo-index.json contains no repositories");
    var list = staticMeasurements(repo);
    function find(token) {
      for (var i = 0; i < list.length; i++) {
        var m = list[i];
        if (!m.available) continue;
        if (m.sha && (m.sha === token || String(m.sha).indexOf(token) === 0)) return m;
      }
      return null;
    }
    var base = find(baseToken);
    var target = find(targetToken);
    if (!base || !target) {
      throw new Error("Static demo index does not include both selected measurements.");
    }
    if (!base.counts || !target.counts) {
      throw new Error("Static demo index does not embed structural metrics for comparison.");
    }
    function delta(field) {
      var a = base.counts[field], b = target.counts[field];
      return (a == null || b == null) ? null : (b - a);
    }
    var d = {
      nodes: delta("nodes"),
      edges: delta("edges"),
      communities: delta("communities"),
      bridges: delta("bridges"),
      commits: null,
      files: null,
      loc: null,
      languages: null,
    };
    return {
      schema: "grail-compare-v1",
      compatible: true,
      base: {
        repo: repoLabel(repo),
        sha: base.sha,
        short: base.short,
        digest: base.digest || null,
        source: base.source,
        counts: base.counts,
        metrics: base.metrics || {},
        provenance: base.provenance,
      },
      target: {
        repo: repoLabel(repo),
        sha: target.sha,
        short: target.short,
        digest: target.digest || null,
        source: target.source,
        counts: target.counts,
        metrics: target.metrics || {},
        provenance: target.provenance,
      },
      delta: d,
      deltas: d,
      note: "Community IDs can change across runs; comparison uses aggregate counts.",
    };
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

  var GRAPH_PALETTE = [
    "#58a6ff", "#3fb950", "#d29922", "#bc8cff", "#f778ba",
    "#39c5cf", "#ff7b72", "#a5d6ff", "#7ee787", "#f2cc60",
    "#d2a8ff", "#56d4dd", "#ffa657", "#8ddb8c"
  ];

  function fmtMetric(value) {
    return value == null ? "—" : String(value);
  }

  function fmtDelta(value) {
    if (value == null) return "unknown";
    var num = Number(value);
    if (!isFinite(num)) return "unknown";
    return (num > 0 ? "+" : "") + String(num);
  }

  function graphColor(community) {
    var n = Number(community) || 0;
    return GRAPH_PALETTE[Math.abs(n) % GRAPH_PALETTE.length];
  }

  function languageText(languages) {
    if (languages == null) return "—";
    if (typeof languages !== "object") return String(languages);
    var keys = Object.keys(languages);
    if (!keys.length) return "0 languages";
    keys.sort(function (a, b) { return (languages[b] || 0) - (languages[a] || 0) || a.localeCompare(b); });
    var shown = keys.slice(0, 4).map(function (k) {
      return k + " (" + languages[k] + ")";
    });
    if (keys.length > 4) shown.push("+" + (keys.length - 4) + " more");
    return shown.join(", ");
  }

  function layoutGraphNodes(nodes) {
    var width = 800, height = 480;
    var cx = width / 2, cy = height / 2;
    var groups = {};
    nodes.forEach(function (node, index) {
      var c = node.community != null ? node.community : 0;
      if (!groups[c]) groups[c] = [];
      groups[c].push(index);
    });
    var keys = Object.keys(groups).sort(function (a, b) { return Number(a) - Number(b); });
    var positions = [];
    nodes.forEach(function (_, i) { positions[i] = { x: cx, y: cy }; });

    if (keys.length <= 1) {
      var group = groups[keys[0]] || [];
      var count = group.length;
      var cols = Math.max(1, Math.ceil(Math.sqrt(count)));
      group.forEach(function (nodeIndex, i) {
        var col = i % cols;
        var row = Math.floor(i / cols);
        positions[nodeIndex] = {
          x: 80 + (col + 0.5) * (640 / cols),
          y: 60 + (row + 0.5) * (360 / Math.max(1, Math.ceil(count / cols)))
        };
      });
      return positions;
    }

    var outerRx = 300;
    var outerRy = 175;
    keys.forEach(function (key, gi) {
      var group = groups[key];
      var angle = (2 * Math.PI * gi) / keys.length - Math.PI / 2;
      var gx = cx + outerRx * Math.cos(angle);
      var gy = cy + outerRy * Math.sin(angle);
      var innerRadius = group.length === 1 ? 0 : Math.min(85, 20 + group.length * 2.4);
      group.forEach(function (nodeIndex, i) {
        var innerAngle = group.length === 1 ? 0 : (2 * Math.PI * i) / group.length;
        var x = gx + innerRadius * Math.cos(innerAngle);
        var y = gy + innerRadius * Math.sin(innerAngle);
        positions[nodeIndex] = {
          x: Math.max(24, Math.min(width - 24, x)),
          y: Math.max(24, Math.min(height - 24, y))
        };
      });
    });
    return positions;
  }

  function renderGraph(data) {
    state.graph = data;
    $("graph-loading").hidden = true;
    $("graph-error").hidden = true;
    var gap = $("graph-gap");
    var body = $("graph-body");

    if (!data || !data.measured) {
      body.hidden = true;
      gap.hidden = false;
      if (data && data.status === "quarantined") {
        text("graph-gap-title", "Measurement quarantined");
      } else if (data && data.status === "artifact_unavailable") {
        text("graph-gap-title", "Measurement artifact unavailable");
      } else {
        text("graph-gap-title", "Measurement gap");
      }
      var reason = (data && (data.reason || data.message)) ||
        "No compatible structural measurement is recorded for this anchor; its structure is unknown, not zero.";
      text(
        "graph-gap-text",
        reason + " Select a measured anchor, or run `grail build` to measure this revision locally."
      );
      text("graph-source", (data && data.status) || "missing");
      return;
    }

    gap.hidden = true;
    body.hidden = false;
    var graph = data.graph || data;
    var counts = data.counts || data.stats || graph.counts || {};
    var metrics = data.metrics || graph.metrics || {};
    text("g-nodes", fmtMetric(counts.nodes));
    text("g-edges", fmtMetric(counts.edges));
    text("g-communities", fmtMetric(counts.communities));
    text("g-bridges", fmtMetric(counts.bridges));
    text("g-files", fmtMetric(metrics.files));
    text("g-languages", languageText(metrics.languages));
    text("g-loc", fmtMetric(metrics.loc));

    var sourceLabel = data.source || (data.provenance && data.provenance.source) || "measured";
    if (data.verified || (data.provenance && data.provenance.verified)) sourceLabel += " · verified";
    text("graph-source", sourceLabel);
    var provenanceBits = [];
    provenanceBits.push("source: " + (data.source || "unknown"));
    if (data.digest) provenanceBits.push("digest " + String(data.digest).slice(0, 12));
    if (data.measured_at) provenanceBits.push("measured " + fmtIso(data.measured_at));
    if (data.publisher) provenanceBits.push("publisher " + data.publisher);
    if (data.origin) provenanceBits.push("origin " + data.origin);
    if (data.reason) provenanceBits.push(String(data.reason));
    text("graph-provenance", provenanceBits.join(" · "));

    var allNodes = graph.nodes || [];
    var allEdges = graph.edges || [];
    var maxNodes = 320;
    var nodes = allNodes.slice(0, maxNodes);
    var truncated = allNodes.length > maxNodes;
    var positions = layoutGraphNodes(nodes);
    var idMap = {};
    nodes.forEach(function (node, i) {
      var key = node.id != null ? String(node.id) : String(i);
      idMap[key] = i;
    });

    var svgParts = [];
    if (!nodes.length) {
      svgParts.push('<text x="400" y="240" text-anchor="middle">No symbols extracted for this graph.</text>');
    } else {
      allEdges.forEach(function (edge) {
        var si = idMap[String(edge.source != null ? edge.source : edge.source_index)];
        var ti = idMap[String(edge.target != null ? edge.target : edge.target_index)];
        if (si == null || ti == null) return;
        var a = positions[si], b = positions[ti];
        var srcNode = nodes[si], dstNode = nodes[ti];
        var cross = srcNode.community !== dstNode.community;
        var title = (edge.relation || "edge") + " " + (edge.provenance || "");
        svgParts.push(
          '<line class="graph-edge' + (cross ? " bridge" : "") + '" x1="' + a.x.toFixed(1) +
          '" y1="' + a.y.toFixed(1) + '" x2="' + b.x.toFixed(1) + '" y2="' + b.y.toFixed(1) +
          '"><title>' + esc(title) + "</title></line>"
        );
      });
      nodes.forEach(function (node, i) {
        var pos = positions[i];
        var degree = (Number(node.degree_in) || 0) + (Number(node.degree_out) || 0);
        var radius = Math.min(10, 2.5 + Math.sqrt(degree || 1) * 1.6);
        var label = node.label || node.key || "";
        var tip = label + " · " + (node.kind || "node") + " · " + (node.file_path || node.file || "") +
          " · community " + (node.community != null ? node.community : 0);
        svgParts.push(
          '<circle class="graph-node" cx="' + pos.x.toFixed(1) + '" cy="' + pos.y.toFixed(1) +
          '" r="' + radius.toFixed(1) + '" fill="' + graphColor(node.community) + '">' +
          "<title>" + esc(tip) + "</title></circle>"
        );
      });
    }
    $("graph-svg").innerHTML = svgParts.join("");

    var communities = graph.communities || [];
    $("graph-communities").innerHTML = communities.length
      ? communities.slice(0, 80).map(function (c) {
          return (
            '<div class="community-item"><span class="community-swatch" style="background:' +
            graphColor(c.id) + '"></span><span>c' + esc(c.id) + " · " + esc(c.label || "") +
            " · " + esc(c.size) + " nodes</span></div>"
          );
        }).join("") + (truncated ? '<div class="community-item muted">Rendering first ' + maxNodes + " of " + allNodes.length + " nodes.</div>" : "")
      : '<div class="community-item muted">No communities recorded.</div>';
  }

  function renderGraphError(message) {
    state.graph = null;
    $("graph-loading").hidden = true;
    $("graph-body").hidden = true;
    $("graph-gap").hidden = true;
    $("graph-error").hidden = false;
    text("graph-error", message);
  }

  function fetchGraph() {
    var current = state.current;
    if (!current || !current.sha) return;
    var id = ++state.graphRequestId;
    $("graph-error").hidden = true;
    if (!state.graph) {
      $("graph-loading").hidden = false;
    }
    var request;
    if (state.staticMode) {
      request = Promise.resolve().then(function () {
        return staticGraphPayload(
          state.staticIndex,
          state.repo,
          current.sha,
          state.resolution,
          state.mode,
          state.asOf
        );
      });
    } else {
      var url =
        "/api/graph?sha=" + encodeURIComponent(current.sha) +
        "&resolution=" + encodeURIComponent(state.resolution) +
        "&mode=" + encodeURIComponent(state.mode) +
        "&as_of=" + encodeURIComponent(current.as_of_ts != null ? String(current.as_of_ts) : String(state.asOf || "")) +
        repoQuery();
      request = getJson(url);
    }
    request
      .then(function (data) {
        if (id !== state.graphRequestId) return;
        renderGraph(data);
      })
      .catch(function (err) {
        if (id !== state.graphRequestId) return;
        renderGraphError(err.message || String(err));
      });
  }

  function measurementLabel(m) {
    var sha = m.sha || "";
    var source = m.source || "measurement";
    var short = m.short || (sha ? String(sha).slice(0, 8) : "?");
    return short + " · " + source;
  }

  function renderMeasurementOptions(index) {
    var raw = (index && index.measurements) || [];
    var seen = {};
    var list = [];
    raw.forEach(function (m) {
      if (!m) return;
      var p = m.provenance || m.measurement || m;
      var key = p.cache_key || {};
      var sha = m.sha || key.commit_sha || p.sha || "";
      var source = m.source || p.source || "missing";
      var available = m.available != null ? !!m.available :
        (source === "local_build" || source === "verified_publisher");
      if (!available || !sha) return;
      if (seen[sha]) return;
      seen[sha] = true;
      m.sha = sha;
      m.source = source;
      m.short = m.short || String(sha).slice(0, 8);
      list.push(m);
    });
    state.measurements = list;

    var baseSelect = $("compare-base");
    var targetSelect = $("compare-target");
    var button = $("compare-run");
    if (!baseSelect || !targetSelect) return;
    var optionsHtml = list.map(function (m, i) {
      return '<option value="' + esc(m.sha) + '" data-index="' + i + '">' +
        esc(measurementLabel(m)) + "</option>";
    }).join("");
    baseSelect.innerHTML = optionsHtml;
    targetSelect.innerHTML = optionsHtml;
    var enough = list.length >= 2;
    baseSelect.disabled = !enough;
    targetSelect.disabled = !enough;
    button.disabled = !enough;
    if (!enough) {
      $("compare-note").hidden = false;
      text(
        "compare-note",
        list.length === 1
          ? "One measurement is recorded; two compatible measurements are required for comparison."
          : "No structural measurements are recorded yet; comparison requires two compatible measurements."
      );
      $("compare-body").hidden = true;
      $("compare-error").hidden = true;
      return;
    }
    $("compare-note").hidden = false;
    text("compare-note", list.length + " measurements available. Select two to compare.");
    var currentSha = state.current && state.current.sha;
    var targetIndex = list.length - 1;
    for (var i = 0; i < list.length; i++) {
      if (currentSha && list[i].sha === currentSha) {
        targetIndex = i;
        break;
      }
    }
    var baseIndex = targetIndex > 0 ? targetIndex - 1 : 0;
    if (targetIndex === 0) targetIndex = 1;
    baseSelect.value = list[baseIndex].sha;
    targetSelect.value = list[targetIndex].sha;
    fetchCompare();
  }

  function syncCompareTarget(sha) {
    if (!state.measurements || state.measurements.length < 2 || !sha) return;
    var found = false;
    for (var i = 0; i < state.measurements.length; i++) {
      if (state.measurements[i].sha === sha) {
        found = true;
        break;
      }
    }
    if (!found) return;
    var targetSelect = $("compare-target");
    var baseSelect = $("compare-base");
    if (!targetSelect || !baseSelect) return;
    if (targetSelect.value !== sha) {
      targetSelect.value = sha;
      if (baseSelect.value === sha) {
        var other = state.measurements.find(function (m) { return m.sha !== sha; });
        if (other) baseSelect.value = other.sha;
      }
      return true;
    }
    return false;
  }

  function renderCompareError(message) {
    state.compare = null;
    $("compare-body").hidden = true;
    $("compare-error").hidden = false;
    text("compare-error", message);
  }

  function compareEntryValue(entry, key) {
    if (!entry) return null;
    if (key === "nodes" || key === "edges" || key === "communities" || key === "bridges") {
      return entry.counts && entry.counts[key] != null ? entry.counts[key] : null;
    }
    if (key === "commits" || key === "files" || key === "loc") {
      return entry.metrics && entry.metrics[key] != null ? entry.metrics[key] : null;
    }
    if (key === "languages") {
      var langs = entry.metrics && entry.metrics.languages;
      if (langs == null || typeof langs !== "object") return null;
      return Object.keys(langs).length;
    }
    return null;
  }

  function renderCompare(data) {
    state.compare = data;
    $("compare-error").hidden = true;
    $("compare-note").hidden = true;
    $("compare-body").hidden = false;
    var base = data.base || {};
    var target = data.target || {};
    text(
      "compare-identity",
      "Base " + (base.short || shortSha(base.sha)) + " (" + (base.source || "?") + ") → Target " +
      (target.short || shortSha(target.sha)) + " (" + (target.source || "?") + ") · " +
      (data.compatible ? "compatible" : "incompatible")
    );
    var delta = data.delta || data.deltas || {};
    var rows = [
      ["Nodes", "nodes"],
      ["Edges", "edges"],
      ["Communities", "communities"],
      ["Bridges", "bridges"],
      ["Commits", "commits"],
      ["Files", "files"],
      ["Languages", "languages"],
      ["LOC", "loc"]
    ];
    $("compare-rows").innerHTML = rows.map(function (row) {
      var label = row[0], key = row[1];
      var bv = compareEntryValue(base, key);
      var tv = compareEntryValue(target, key);
      var dv = delta[key];
      var cls = "unknown";
      if (dv != null && Number(dv) > 0) cls = "up";
      else if (dv != null && Number(dv) < 0) cls = "down";
      return (
        "<tr><td>" + esc(label) + "</td><td>" + esc(fmtMetric(bv)) + "</td><td>" +
        esc(fmtMetric(tv)) + '</td><td class="' + cls + '">' + esc(fmtDelta(dv)) + "</td></tr>"
      );
    }).join("");
    var langDelta = delta.languages;
    var langNote = "Language changes unknown (not recorded for one or both measurements).";
    if (langDelta && typeof langDelta === "object") {
      var changed = Object.keys(langDelta).filter(function (k) { return Number(langDelta[k]) !== 0; });
      langNote = changed.length
        ? "Language file delta: " + changed.sort().map(function (k) {
            return k + " " + fmtDelta(langDelta[k]);
          }).join(", ")
        : "Language file counts unchanged.";
    }
    text("compare-language-note", langNote + " · Missing data is unknown, never zero.");
  }

  function fetchCompare() {
    if (!state.measurements || state.measurements.length < 2) return;
    var baseSelect = $("compare-base");
    var targetSelect = $("compare-target");
    if (!baseSelect || !targetSelect) return;
    var base = baseSelect.value;
    var target = targetSelect.value;
    if (!base || !target) return;
    var id = ++state.compareRequestId;
    var request;
    if (state.staticMode) {
      request = Promise.resolve().then(function () {
        return staticComparePayload(state.staticIndex, state.repo, base, target);
      });
    } else {
      var url =
        "/api/compare?repo=" + encodeURIComponent(state.repo || "") +
        "&base=" + encodeURIComponent(base) +
        "&target=" + encodeURIComponent(target);
      request = getJson(url);
    }
    request
      .then(function (data) {
        if (id !== state.compareRequestId) return;
        renderCompare(data);
      })
      .catch(function (err) {
        if (id !== state.compareRequestId) return;
        renderCompareError(err.message || String(err));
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
    fetchGraph();
    var compareChanged = syncCompareTarget(data.sha);
    if (compareChanged) fetchCompare();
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
    var request;
    if (state.staticMode) {
      request = Promise.resolve().then(function () {
        return staticStatePayload(
          state.staticIndex,
          state.repo,
          state.resolution,
          state.mode,
          state.asOf
        );
      });
    } else {
      var url =
        "/api/state?as_of=" + encodeURIComponent(String(state.asOf)) +
        "&resolution=" + encodeURIComponent(state.resolution) +
        "&mode=" + encodeURIComponent(state.mode) +
        repoQuery();
      request = getJson(url);
    }
    request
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
    var request;
    if (state.staticMode) {
      request = Promise.resolve().then(function () {
        return staticTimelinePayload(state.staticIndex, state.repo, state.resolution);
      });
    } else {
      var url =
        "/api/timeline?resolution=" + encodeURIComponent(state.resolution) + repoQuery();
      request = getJson(url);
    }
    return request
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

  function loadStaticIndex() {
    return getJson("./demo-index.json").then(function (data) {
      state.staticIndex = data;
      state.staticMode = true;
      var index = staticIndexPayload(data, state.repo);
      state.repo = index.repo;
      renderOverview(index);
      renderMeasurementOptions(index);
      return loadTimeline(false);
    });
  }

  function loadIndex() {
    return getJson("/api/index" + (state.repo ? "?repo=" + encodeURIComponent(state.repo) : ""))
      .then(function (index) {
        state.staticMode = false;
        state.staticIndex = null;
        state.repo = index.repo;
        renderOverview(index);
        renderMeasurementOptions(index);
        return loadTimeline(false);
      })
      .catch(function () {
        // GitHub Pages serves the viewer statically without the loopback API;
        // fall back to the exported demo index instead.
        return loadStaticIndex().catch(function (err) {
          renderStateError(err.message || String(err));
        });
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
      state.graph = null;
      state.compare = null;
      loadIndex();
    });
    $("compare-run").addEventListener("click", fetchCompare);
    $("compare-base").addEventListener("change", fetchCompare);
    $("compare-target").addEventListener("change", fetchCompare);
  }

  bindEvents();
  loadIndex();
})();
