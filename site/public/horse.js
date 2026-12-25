/* The iron horse of the home page, drawn live.
 *
 * WebGL 2 and nothing else: no library, no model file. The horse is the cage of 102 points
 * below, in the logo's own 1024-unit space, each with half the thickness of the body there.
 * Three rounds of Loop subdivision turn it into the smooth plates you see; the "seams" are
 * where the plates part and the fire inside shows, the "grooves" are cut into the face.
 *
 * Its mane is the event loop: operations queue on the nine segments, one io_uring_enter
 * sends them all, and the next turn starts. The line in the hero counts along.
 *
 * It costs what giong promises: nothing while it is off screen, in a background tab, paused,
 * or for a reader who asked for reduced motion. Without WebGL, or on a machine that would have
 * to draw this on its CPU, the still picture takes its place, and only then is it loaded. */
(function () {
  "use strict";
  var SEGMENTS = 9;
  function nums(s) { return s.split(" ").map(function (p) { return p.split(",").map(Number); }); }
  var CAGE = {
    points: nums("652,342,24 694,289,40 736,232,44 739,300,32 741,368,30 772,406,33 803,445,33 806,470,33 " +
      "835,514,30 864,559,28 894,603,24 884,642,22 866,675,20 824,677,18 783,676,20 752,646,26 " +
      "722,616,32 673,603,42 622,594,46 612,628,46 655,686,52 697,754,56 731,836,62 757,930,68 " +
      "782,1040,74 800,1150,80 660,1160,150 500,1160,160 340,1160,110 250,1150,50 268,1050,46 " +
      "290,950,42 300,870,38 302,785,34 304,697,30 330,622,26 376,560,24 430,508,22 482,466,22 " +
      "440,468,15 404,480,10 364,496,3 396,450,12 440,406,16 500,370,20 570,350,24 714,356,62 " +
      "716,300,54 688,384,72 748,394,50 782,444,54 700,424,78 738,440,72 727,470,60 774,481,58 " +
      "771,459,62 748,512,78 806,548,60 796,508,54 840,592,46 868,612,44 850,640,38 812,612,48 " +
      "802,652,34 760,592,58 744,552,74 700,590,62 662,566,92 640,512,108 694,522,100 668,462,94 " +
      "622,448,86 598,490,96 594,540,92 624,580,72 578,585,48 566,530,56 574,455,60 604,408,64 " +
      "642,384,60 558,392,46 508,424,50 520,496,72 462,548,66 410,606,62 366,690,64 468,640,96 " +
      "540,612,86 604,690,76 530,726,114 428,764,106 352,810,76 640,790,92 562,840,130 440,890,126 " +
      "352,930,84 696,900,92 604,960,142 480,1000,146 372,1040,104 712,1040,110 600,1080,154"),
    faces: nums("80,45,44 28,27,99 99,95,31 57,9,8 90,93,89 94,93,90 97,93,94 91,95,94 94,90,91 44,43,81 " +
      "80,44,81 96,93,97 99,31,30 30,29,28 30,28,99 5,4,49 48,51,49 49,4,48 78,45,80 3,2,47 " +
      "100,23,96 96,97,100 61,12,11 13,12,61 96,23,22 55,54,7 58,57,8 7,54,58 58,8,7 42,41,40 " +
      "86,87,83 89,87,86 86,90,89 89,93,92 22,21,92 92,21,20 92,93,96 92,96,22 98,97,94 99,27,98 " +
      "48,0,79 0,45,79 79,45,78 79,51,48 46,0,48 48,4,46 46,4,3 46,3,47 47,2,1 1,0,46 46,47,1 " +
      "100,25,24 24,23,100 26,25,100 59,9,57 11,10,60 61,11,60 59,61,60 60,10,9 60,9,59 63,14,13 " +
      "63,13,61 50,6,5 52,5,49 50,5,52 52,55,50 49,51,52 15,14,63 64,57,65 81,43,38 83,36,84 " +
      "86,83,84 88,89,92 92,20,88 88,20,19 88,87,89 19,87,88 32,91,33 31,95,32 32,95,91 79,78,71 " +
      "83,87,76 100,97,101 26,100,101 101,27,26 98,27,101 101,97,98 62,61,59 63,61,62 62,57,64 " +
      "59,57,62 62,64,15 15,63,62 15,64,16 37,83,38 37,36,83 84,36,35 38,83,82 82,83,76 82,81,38 " +
      "66,64,65 16,64,66 66,17,16 66,65,69 70,51,79 70,79,71 69,65,56 58,54,56 56,57,58 65,57,56 " +
      "18,17,74 68,73,74 68,69,70 70,71,68 39,42,40 39,43,42 38,43,39 35,34,85 85,84,35 91,90,85 " +
      "85,90,86 85,86,84 85,34,33 33,91,85 77,80,81 77,81,82 78,80,77 71,78,77 67,17,66 66,69,67 " +
      "74,17,67 67,69,68 68,74,67 70,69,53 53,69,56 52,51,53 53,51,70 56,54,53 53,54,55 53,55,52 " +
      "75,87,19 75,19,18 76,87,75 75,73,76 74,73,75 18,74,75 82,76,72 77,82,72 76,73,72 72,73,68 " +
      "68,71,72 72,71,77 99,94,95 99,98,94 6,55,7 6,50,55"),
    seams: nums("0,79 79,71 71,72 72,73 73,74 74,18 36,84 84,86 86,87 87,19 33,91 91,90 90,89 89,88 88,20 " +
      "30,99 99,94 94,93 93,92 92,22"),
    grooves: nums("51,48 48,46 51,52 52,55 55,6 51,53 53,56 56,58 58,8 56,65 65,64 64,15 62,59 59,9 62,63 63,13 " +
      "64,62"),
    creases: nums("51,52 52,55 56,57 57,59 70,69 69,56 73,68 68,69"),
    eye: [51, 52, 53, 54, 55],
    corners: [2, 41, 10, 12, 14, 0, 18, 4],
    outline: 46
  };

  // ------------------------------------------------------------------ small vectors
  function sub(a, b) { return [a[0] - b[0], a[1] - b[1], a[2] - b[2]]; }
  function cross(a, b) { return [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]; }
  function unit(a) { var l = Math.hypot(a[0], a[1], a[2]) || 1; return [a[0] / l, a[1] / l, a[2] / l]; }
  function key(a, b) { return a < b ? a * 65536 + b : b * 65536 + a; }   // one number for an edge

  // Logo units to the scene's: the middle of the horse is the origin, y points up.
  var SCALE = 400, MIDX = 560, MIDY = 600;
  function place(p, side) { return [(p[0] - MIDX) / SCALE, (MIDY - p[1]) / SCALE, side * p[2] / SCALE]; }

  // ------------------------------------------------------------------ the body
  /** Vertices of the body: position, normal, distance to the nearest seam and groove, eye. */
  function body(rounds) {
    var n = CAGE.points.length, pts = [], faces = [], corner = {};
    var sharp = new Set(), seams = new Set(), grooves = new Set();
    [1, -1].forEach(function (side) { CAGE.points.forEach(function (p) { pts.push(place(p, side)); }); });
    function add(a, b, c) { faces.push([a, b, c, [a, b, c].every(function (i) { return CAGE.eye.indexOf(i % n) >= 0; }) ? 1 : 0]); }
    CAGE.faces.forEach(function (f) { add(f[0], f[1], f[2]); add(f[0] + n, f[2] + n, f[1] + n); });
    for (var i = 0; i < CAGE.outline; i++) {         // the strip that joins the two halves
      var j = (i + 1) % CAGE.outline;
      add(i, j + n, i + n); add(i, j, j + n);
      sharp.add(key(i, j)).add(key(i + n, j + n));
    }
    [0, n].forEach(function (o) {
      CAGE.corners.forEach(function (c) { corner[c + o] = true; });
      CAGE.creases.forEach(function (e) { sharp.add(key(e[0] + o, e[1] + o)); });
      CAGE.grooves.forEach(function (e) { grooves.add(key(e[0] + o, e[1] + o)); });
      CAGE.seams.forEach(function (e) { var k = key(e[0] + o, e[1] + o); seams.add(k); sharp.add(k); });
    });

    // Loop subdivision that keeps the sharp edges and the corners where they are.
    for (var round = 0; round < rounds; round++) {
      var edges = new Map(), near = pts.map(function () { return []; }), ends = pts.map(function () { return []; });
      faces.forEach(function (f) {
        for (var c = 0; c < 3; c++) {
          var a = f[c], b = f[(c + 1) % 3], k = key(a, b), e = edges.get(k);
          if (e) { e.far.push(f[(c + 2) % 3]); continue; }
          edges.set(k, { a: a, b: b, far: [f[(c + 2) % 3]], mid: 0 });
          near[a].push(b); near[b].push(a);
          if (sharp.has(k)) { ends[a].push(b); ends[b].push(a); }
        }
      });
      var next = pts.map(function (p, v) {
        var line = ends[v], ring = near[v], x = 0, y = 0, z = 0;
        if (corner[v] || line.length > 2) return p;
        if (line.length === 2) return p.map(function (u, c) { return 0.75 * u + 0.125 * (pts[line[0]][c] + pts[line[1]][c]); });
        var w = 3 / 8 + Math.cos(2 * Math.PI / ring.length) / 4, beta = (5 / 8 - w * w) / ring.length, own = 1 - ring.length * beta;
        for (var i = 0; i < ring.length; i++) { var q = pts[ring[i]]; x += q[0]; y += q[1]; z += q[2]; }
        return [p[0] * own + x * beta, p[1] * own + y * beta, p[2] * own + z * beta];
      });
      var kept = [sharp, seams, grooves].map(function () { return new Set(); });
      edges.forEach(function (e, k) {
        var a = pts[e.a], b = pts[e.b], c = pts[e.far[0]], d = pts[e.far[1]], m = e.mid = next.length;
        next.push(a.map(function (x, i) { return sharp.has(k) ? (x + b[i]) / 2 : 0.375 * (x + b[i]) + 0.125 * (c[i] + d[i]); }));
        [sharp, seams, grooves].forEach(function (s, i) { if (s.has(k)) kept[i].add(key(e.a, m)).add(key(e.b, m)); });
      });
      var split = [];
      faces.forEach(function (f) {
        var a = f[0], b = f[1], c = f[2], x = edges.get(key(a, b)).mid, y = edges.get(key(b, c)).mid, z = edges.get(key(c, a)).mid;
        split.push([a, x, z, f[3]], [x, b, y, f[3]], [z, y, c, f[3]], [x, y, z, f[3]]);
      });
      pts = next; faces = split; sharp = kept[0]; seams = kept[1]; grooves = kept[2];
    }

    // Normals are shared around a point, but not across a sharp edge: a point on none has one,
    // a point on some has one for each side of them.
    var flat = faces.map(function (f) { return cross(sub(pts[f[1]], pts[f[0]]), sub(pts[f[2]], pts[f[0]])); });
    var around = pts.map(function () { return [0, 0, 0]; }), torn = pts.map(function () { return false; }), sides = new Map();
    faces.forEach(function (f, i) {
      for (var c = 0; c < 3; c++) {
        var v = f[c], w = f[(c + 1) % 3], k = key(v, w), sum = around[v];
        for (var q = 0; q < 3; q++) sum[q] += flat[i][q];
        if (sharp.has(k)) torn[v] = torn[w] = true;
        if (sides.has(k)) sides.get(k).push(i); else sides.set(k, [i]);
      }
    });
    around = around.map(unit);
    function normal(face, v) {
      if (!torn[v]) return around[v];
      var sum = flat[face].slice(), seen = [face], f = faces[face], c = f.indexOf(v);
      [f[(c + 1) % 3], f[(c + 2) % 3]].forEach(function (w) {
        for (var cur = face; ;) {
          var k = key(v, w), pair = sides.get(k), nx = pair[0] === cur ? pair[1] : pair[0], g;
          if (sharp.has(k) || seen.indexOf(nx) >= 0) return;
          seen.push(nx);
          for (var q = 0; q < 3; q++) sum[q] += flat[nx][q];
          for (cur = nx, g = 0; faces[nx][g] === v || faces[nx][g] === w;) g++;
          w = faces[nx][g];
        }
      });
      return unit(sum);
    }
    function distances(set) {
      var lines = [];
      set.forEach(function (k) {
        var a = pts[Math.floor(k / 65536)], d = sub(pts[k % 65536], a);
        lines.push(a[0], a[1], a[2], d[0], d[1], d[2], 1 / (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]));
      });
      lines = new Float64Array(lines);
      return pts.map(function (p) {
        var best = 81;
        for (var i = 0; i < lines.length; i += 7) {
          if (lines[i + 2] * p[2] < -1e-4) continue;  // the other half of the body
          var x = p[0] - lines[i], y = p[1] - lines[i + 1], z = p[2] - lines[i + 2], a = lines[i + 3], b = lines[i + 4], c = lines[i + 5];
          var t = (x * a + y * b + z * c) * lines[i + 6];
          t = t < 0 ? 0 : t > 1 ? 1 : t;
          x -= t * a; y -= t * b; z -= t * c;
          var far = x * x + y * y + z * z;
          if (far < best) best = far;
        }
        return Math.sqrt(best);
      });
    }
    var toSeam = distances(seams), toGroove = distances(grooves), out = new Float32Array(faces.length * 27), at = 0;
    faces.forEach(function (f, i) {
      for (var c = 0; c < 3; c++) {
        var v = f[c], p = pts[v], m = normal(i, v);
        out[at++] = p[0]; out[at++] = p[1]; out[at++] = p[2];
        out[at++] = m[0]; out[at++] = m[1]; out[at++] = m[2];
        out[at++] = toSeam[v]; out[at++] = toGroove[v]; out[at++] = f[3];
      }
    });
    return out;
  }

  // ------------------------------------------------------------------ the mane
  var HUBX = (502 - MIDX) / SCALE, HUBY = (MIDY - 557) / SCALE, OUTER = 371 / SCALE, INNER = 289 / SCALE;
  var RAD = Math.PI / 180, STEP = 18.4 * RAD, GAP = 3.4 * RAD, START = 226 * RAD;
  function onRing(r, a, z) { return [HUBX + r * Math.sin(a), HUBY + r * Math.cos(a), z]; }

  /** Nine blocks of a ring: position, normal, segment, and where on its lit face (0 to 1). */
  function mane() {
    var out = [], half = 34 / SCALE, SLICES = 8;
    for (var k = 0; k < SEGMENTS; k++) {
      var from = START + k * STEP + GAP / 2, wide = STEP - GAP;
      for (var s = 0; s < SLICES; s++) {
        var u = s / SLICES, v = (s + 1) / SLICES, a = from + wide * u, b = from + wide * v;
        var up = onRing(1, (a + b) / 2, 0).map(function (x, c) { return x - [HUBX, HUBY, 0][c]; });
        var quad = function (c0, c1, c2, c3, m, lit) {
          [c0, c1, c2, c0, c2, c3].forEach(function (c) {
            var p = onRing(c[0] ? OUTER : INNER, c[1] ? b : a, c[2] ? half : -half);
            out.push(p[0], p[1], p[2], m[0], m[1], m[2], k, lit ? c[0] : -1, c[1] ? v : u);
          });
        };
        quad([0, 0, 1], [0, 1, 1], [1, 1, 1], [1, 0, 1], [0, 0, 1], true);
        quad([0, 0, 0], [1, 0, 0], [1, 1, 0], [0, 1, 0], [0, 0, -1], true);
        quad([1, 0, 1], [1, 1, 1], [1, 1, 0], [1, 0, 0], up);
        quad([0, 0, 1], [0, 0, 0], [0, 1, 0], [0, 1, 1], [-up[0], -up[1], 0]);
        if (s === 0) quad([0, 0, 1], [1, 0, 1], [1, 0, 0], [0, 0, 0], [-Math.cos(a), Math.sin(a), 0]);
        if (s === SLICES - 1) quad([0, 1, 1], [0, 1, 0], [1, 1, 0], [1, 1, 1], [Math.cos(b), -Math.sin(b), 0]);
      }
    }
    return new Float32Array(out);
  }

  /** Sparks: where each starts and four random numbers. Most leave the mane, some the ground. */
  function sparks(count) {
    var seed = 77, out = [];
    function rnd() { seed = (seed * 16807) % 2147483647; return seed / 2147483647; }
    for (var i = 0; i < count; i++) {
      var p = rnd() < 0.75
        ? onRing(INNER + (OUTER - INNER) * rnd(), START + rnd() * 9 * STEP, (rnd() - 0.5) * 0.2)
        : [(rnd() - 0.5) * 2.4, -1.2 + rnd() * 0.3, (rnd() - 0.5) * 1.4];
      out.push(p[0], p[1], p[2], rnd(), rnd(), rnd(), rnd());
    }
    return new Float32Array(out);
  }

  // ------------------------------------------------------------------ shaders
  // smoothstep() is only defined with its edges in rising order: this one falls from hi to lo.
  var FALL = "float fall(float hi, float lo, float x) { return 1. - smoothstep(lo, hi, x); }\n";
  var CAMERA = FALL + "uniform mat4 uProj; uniform mat3 uTurn; uniform vec3 uMove;\n" +
    "vec3 world(vec3 p) { return uTurn * p; }\nvec4 clip(vec3 w) { return uProj * vec4(w + uMove, 1.0); }\n";
  // ember(h): iron as it heats, from dull red through the brand's orange to nearly white.
  var LIGHT = FALL + `
    vec3 film(vec3 c) { vec3 x = max(c - .004, 0.); return (x * (6.2 * x + .5)) / (x * (6.2 * x + 1.7) + .06); }
    vec3 tone(vec3 c) { float p = max(c.r, max(c.g, c.b)) + 1e-5; return mix(film(c), pow(c / p, vec3(.72)) * film(vec3(p)), .62); }
    vec3 ember(float h) {
      h = clamp(h, 0., 1.5);
      vec3 c = mix(vec3(.10, .012, .004), vec3(1., .155, .024), smoothstep(0., .55, h));
      c = mix(c, vec3(1., .25, .036), smoothstep(.55, 1., h));
      return mix(c, vec3(1., .60, .22), smoothstep(1., 1.5, h));
    }
    float hash(vec3 p) { return fract(sin(dot(p, vec3(12.9898, 78.233, 37.719))) * 43758.5453); }
    float noise(vec3 p) {
      vec3 i = floor(p), f = fract(p); f = f * f * (3. - 2. * f);
      return mix(mix(mix(hash(i), hash(i + vec3(1, 0, 0)), f.x), mix(hash(i + vec3(0, 1, 0)), hash(i + vec3(1, 1, 0)), f.x), f.y),
                 mix(mix(hash(i + vec3(0, 0, 1)), hash(i + vec3(1, 0, 1)), f.x), mix(hash(i + vec3(0, 1, 1)), hash(i + vec3(1, 1, 1)), f.x), f.y), f.z);
    }
  `;
  var BODY_V = CAMERA + `
    uniform float uInside;
    layout(location=0) in vec3 aPos; layout(location=1) in vec3 aNormal; layout(location=2) in vec2 aLine; layout(location=3) in float aEye;
    out vec3 vWorld, vNormal, vModel; out vec2 vLine; flat out float vEye;
    void main() {
      vec3 p = aPos;
      if (uInside > 0.) { p -= aNormal * uInside * step(abs(aNormal.z), .05); p.z *= .92; }
      vModel = aPos; vWorld = world(p); vNormal = uTurn * aNormal; vLine = aLine; vEye = aEye;
      gl_Position = clip(vWorld);
    }`;
  var BODY_F = LIGHT + `
    in vec3 vWorld, vNormal, vModel; in vec2 vLine; flat in float vEye; out vec4 color;
    uniform vec3 uMove, uLamp[9]; uniform float uHeat[9], uRise, uFlash, uTime, uInside;
    float box(vec2 p, vec2 c, vec2 s, float blur) { vec2 q = abs(p - c) - s; return fall(blur, -blur, max(q.x, q.y)); }
    // The studio around the horse: soft boxes that the iron mirrors.
    vec3 studio(vec3 r) {
      vec2 a = vec2(atan(r.x, r.z), asin(clamp(r.y, -1., 1.)));
      vec3 c = mix(vec3(.004, .004, .005), vec3(.030, .035, .045), smoothstep(-.6, 1.3, a.y));
      c += vec3(.78, .88, 1.) * 1.05 * box(a, vec2(-.15, .98), vec2(.80, .13), .15);
      c += vec3(.80, .90, 1.) * .72 * box(a, vec2(1.36, .10), vec2(.13, .58), .13);
      c += vec3(.70, .80, 1.) * .30 * box(a, vec2(.35, -.30), vec2(.35, .05), .05);
      c += vec3(1., .20, .04) * .16 * box(a, vec2(-1.85, .1), vec2(.40, .9), .30);
      return c + vec3(.55, .68, .90) * .10 * fall(1.6, 0., length(a - vec2(.75, .35)));
    }
    void main() {
      // It rises out of the ground: what the fire has not reached yet is not there.
      float d = uRise + (noise(vModel * 5.) - .5) * .35 - vModel.y;
      if (d < 0.) discard;
      float all = 0.; for (int i = 0; i < 9; i++) all += uHeat[i] / 9.;
      float fade = smoothstep(-1.30, -.62, vModel.y);
      if (uInside > 0.) {
        if (vLine.x > .07) discard;
        float t = noise(vModel * 7. + vec3(0., -uTime * .5, 0.));
        color = vec4(tone(ember(.30 + .80 * all + uFlash * .6 + .35 * (t - .5)) * (.9 + .6 * all)) * fade, fade);
        return;
      }
      const float GAP = .0085;
      if (vLine.x < GAP) discard;
      // The plates are bevelled where they meet: lean the normal towards the line.
      vec3 dx = dFdx(vWorld), dy = dFdy(vWorld), N = normalize(vNormal);
      vec3 r1 = cross(dy, N), r2 = cross(N, dx); float det = dot(dx, r1), k = sign(det) / (abs(det) + 1e-9);
      vec3 toSeam = (r1 * dFdx(vLine.x) + r2 * dFdy(vLine.x)) * k, toGroove = (r1 * dFdx(vLine.y) + r2 * dFdy(vLine.y)) * k;
      N = normalize(N - toSeam * .9 * (1. - smoothstep(GAP, GAP + .014, vLine.x)) - toGroove * .8 * (1. - smoothstep(0., .011, vLine.y)));
      float fine = noise(vModel * 60.), broad = noise(vModel * 9.);
      N = normalize(N + (fine - .5) * .014 + (broad - .5) * .012);
      vec3 V = normalize(-uMove - vWorld), R = reflect(-V, N); float nv = max(dot(N, V), 0.);
      vec3 c = studio(R) * mix(vec3(.46, .47, .50), vec3(1.), pow(1. - nv, 5.)) * (.78 + .22 * broad);
      for (int i = 0; i < 9; i++) {
        vec3 L = uLamp[i] - vWorld; float q = dot(L, L); L /= sqrt(q);
        float nh = max(dot(N, normalize(L + V)), 0.), nl = max(dot(N, L), 0.), s = .030 / pow(nh * nh * (.030 - 1.) + 1., 2.);
        c += ember(uHeat[i]) * uHeat[i] * nl * (s * .020 + .012) / (q + .05);
      }
      float w = max(fwidth(vLine.y) * 1.1, .004);
      c *= 1. - .9 * (1. - smoothstep(w * .35, w, vLine.y));
      c += ember(.45 + .6 * all) * exp(-(vLine.x - GAP) * 42.) * (.10 + .30 * all + uFlash * .5);
      c += vec3(.55, .68, .90) * .42 * pow(1. - nv, 3.) * smoothstep(-.2, .7, (N.x + N.y) * .6);
      if (vEye > .5) { float e = smoothstep(.0, .055, vLine.y); c = ember(.55 + .95 * e + uFlash * .4) * (.35 + 2.4 * e * e) * (.35 + .75 * all); }
      c += ember(1.5 * fall(.16, 0., d)) * fall(.22, 0., d) * 2.;
      color = vec4(tone(c) * fade, fade);
    }`;
  var MANE_V = CAMERA + `
    layout(location=0) in vec3 aPos; layout(location=1) in vec3 aNormal; layout(location=2) in float aSegment; layout(location=3) in vec2 aFace;
    out vec3 vWorld, vNormal, vModel; out vec2 vFace; flat out int vSegment;
    void main() { vModel = aPos; vWorld = world(aPos); vNormal = uTurn * aNormal; vFace = aFace; vSegment = int(aSegment + .5); gl_Position = clip(vWorld); }`;
  // A block of the mane: an iron frame around a panel that lights up when an operation queues.
  var MANE_F = LIGHT + `
    in vec3 vWorld, vNormal, vModel; in vec2 vFace; flat in int vSegment; out vec4 color;
    uniform vec3 uMove; uniform float uHeat[9], uRise;
    void main() {
      float d = uRise + .1 + (noise(vModel * 5.) - .5) * .35 - vModel.y;
      if (d < 0.) discard;
      vec3 forge = ember(1.5 * fall(.16, 0., d)) * fall(.22, 0., d) * 2.;
      vec3 r = reflect(normalize(vWorld + uMove), normalize(vNormal)); float h = uHeat[vSegment];
      if (vFace.x < -.5) { color = vec4(tone(vec3(.006, .006, .008) + vec3(.17, .20, .24) * smoothstep(.5, .8, r.y) + ember(h) * h * .035 + forge), 1.); return; }
      vec2 e = min(vFace, 1. - vFace) * vec2(82., 105.); float edge = min(e.x, e.y), deep = (edge - 7.) / 34.;
      vec3 frame = vec3(.012, .013, .016) + vec3(.25, .28, .32) * smoothstep(.55, .75, r.y) + vec3(.05) * fall(3., 1., edge) + ember(h) * h * .10 * smoothstep(2., 7., edge);
      vec3 panel = vec3(.010, .010, .012) + ember(.46 + h * (.34 + .62 * smoothstep(.1, 1.1, deep))) * (.80 + 2.6 * smoothstep(.15, 1.2, deep)) * h;
      color = vec4(tone(mix(frame, panel, smoothstep(6., 8., edge)) + forge), 1.);
    }`;
  var GLOW_V = "layout(location=0) in vec2 aPos; out vec2 vPos; void main() { vPos = aPos; gl_Position = vec4(aPos, 0., 1.); }";
  var GLOW_F = LIGHT + `
    in vec2 vPos; out vec4 color; uniform vec2 uSpot[9]; uniform float uHeat[9], uAspect, uNear, uGrain;
    void main() {
      vec3 c = vec3(0.);
      for (int i = 0; i < 9; i++) { vec2 d = (vPos - uSpot[i]) * vec2(uAspect, 1.); float r = dot(d, d) * uNear; c += ember(uHeat[i]) * uHeat[i] * (.075 * exp(-r * 9.) + .030 / (1. + r * 14.)); }
      c *= fall(1., .5, abs(vPos.x)) * fall(1., .55, abs(vPos.y));
      c /= c + .9;
      c = max(c + (hash(vec3(gl_FragCoord.xy, 1.)) - .5) * uGrain * step(.004, c.r), 0.);
      color = vec4(c, max(c.r, max(c.g, c.b)));
    }`;
  var SPARK_V = CAMERA + `
    layout(location=0) in vec3 aPos; layout(location=1) in vec4 aSeed; uniform float uTime, uRise, uSize; out float vAlpha, vHeat;
    void main() {
      float t = fract(aSeed.x + uTime * (.05 + .09 * aSeed.y)); vec3 p = aPos;
      p.y += t * (.9 + aSeed.z * .9); p.x += sin(t * 7. + aSeed.w * 6.28) * .10 * t - .35 * t * t * aSeed.z; p.z += cos(t * 6. + aSeed.x * 6.28) * .14 * t;
      gl_Position = clip(world(p)); vec2 s = abs(gl_Position.xy / gl_Position.w);
      vHeat = (1. - t) * 1.2;
      vAlpha = smoothstep(0., .06, t) * fall(1., .45, t) * step(p.y - .9, uRise) * fall(1., .85, max(s.x, s.y));
      gl_PointSize = uSize * (1.2 + 3.2 * aSeed.w * aSeed.w * aSeed.w) * (1. - .5 * t) / gl_Position.w;
    }`;
  var SPARK_F = LIGHT + `
    in float vAlpha, vHeat; out vec4 color;
    void main() { vec2 d = gl_PointCoord - .5; float r = dot(d, d) * 4.; if (r > 1.) discard; vec3 c = ember(vHeat) * exp(-r * 3.) * vAlpha; color = vec4(c, max(c.r, max(c.g, c.b))); }`;

  // ------------------------------------------------------------------ the renderer
  /** Prepares `canvas` and calls `ready(draw)` once the shaders are compiled, or `ready(null)`
   *  when they cannot be. False without WebGL 2. */
  function renderer(canvas, options, ready) {
    var gl = canvas.getContext("webgl2", {
      alpha: true, antialias: true, premultipliedAlpha: true, powerPreference: "low-power",
      failIfMajorPerformanceCaveat: !options.anyway, preserveDrawingBuffer: !!options.keep
    });
    if (!gl) return false;
    var parallel = gl.getExtension("KHR_parallel_shader_compile");

    function program(vertex, fragment) {
      var p = gl.createProgram();
      [[gl.VERTEX_SHADER, vertex], [gl.FRAGMENT_SHADER, fragment]].forEach(function (s) {
        var o = gl.createShader(s[0]);
        gl.shaderSource(o, "#version 300 es\nprecision highp float;\n" + s[1]);
        gl.compileShader(o);
        gl.attachShader(p, o);
      });
      gl.linkProgram(p);
      return { id: p, at: {} };
    }
    function finish(p) {
      if (!gl.getProgramParameter(p.id, gl.LINK_STATUS)) throw new Error(gl.getProgramInfoLog(p.id) || "WebGL program");
      for (var i = 0, n = gl.getProgramParameter(p.id, gl.ACTIVE_UNIFORMS); i < n; i++) {
        var name = gl.getActiveUniform(p.id, i).name.replace("[0]", "");
        p.at[name] = gl.getUniformLocation(p.id, name);
      }
    }
    function buffer(data, sizes) {
      var id = gl.createVertexArray(), width = sizes.reduce(function (a, b) { return a + b; }, 0), offset = 0;
      gl.bindVertexArray(id);
      gl.bindBuffer(gl.ARRAY_BUFFER, gl.createBuffer());
      gl.bufferData(gl.ARRAY_BUFFER, data, gl.STATIC_DRAW);
      sizes.forEach(function (size, i) {
        gl.enableVertexAttribArray(i);
        gl.vertexAttribPointer(i, size, gl.FLOAT, false, width * 4, offset * 4);
        offset += size;
      });
      return { id: id, count: data.length / width };
    }
    var bodyP = program(BODY_V, BODY_F), maneP = program(MANE_V, MANE_F), glowP = program(GLOW_V, GLOW_F), sparkP = program(SPARK_V, SPARK_F);
    var all = [bodyP, maneP, glowP, sparkP];
    var bodyB = buffer(body(options.rounds || 3), [3, 3, 2, 1]), maneB = buffer(mane(), [3, 3, 1, 2]);
    var glowB = buffer(new Float32Array([-1, -1, 3, -1, -1, 3]), [2]), sparkB = buffer(sparks(options.sparks || 700), [3, 4]);
    var proj = new Float32Array(16), turn = new Float32Array(9), move = new Float32Array(3);
    var lamp = new Float32Array(27), spot = new Float32Array(18), values;

    function use(p, b) {
      gl.useProgram(p.id);
      gl.bindVertexArray(b.id);
      Object.keys(p.at).forEach(function (name) {
        var v = values[name], at = p.at[name];
        if (name === "uProj") gl.uniformMatrix4fv(at, false, v);
        else if (name === "uTurn") gl.uniformMatrix3fv(at, false, v);
        else if (name === "uMove" || name === "uLamp") gl.uniform3fv(at, v);
        else if (name === "uSpot") gl.uniform2fv(at, v);
        else if (name === "uHeat") gl.uniform1fv(at, v);
        else if (v != null) gl.uniform1f(at, v);
      });
    }
    /** One frame. `s`: heat (9 numbers), yaw, pitch, x, y, far, time, rise, flash. */
    function draw(s) {
      var w = canvas.width, h = canvas.height, aspect = w / h, f = 1 / Math.tan(0.42), n = 0.5, z = 20;
      proj.set([f / aspect, 0, 0, 0, 0, f, 0, 0, 0, 0, -(z + n) / (z - n), -1, 0, 0, -2 * z * n / (z - n), 0]);
      var cy = Math.cos(s.yaw), sy = Math.sin(s.yaw), cx = Math.cos(s.pitch), sx = Math.sin(s.pitch);
      turn.set([cy, sx * sy, -cx * sy, 0, cx, sx, sy, -sx * cy, cx * cy]);
      move.set([s.x, s.y, -s.far]);
      for (var i = 0; i < SEGMENTS; i++) {
        var p = onRing(330 / SCALE, START + (i + 0.5) * STEP, 0);
        for (var c = 0; c < 3; c++) lamp[3 * i + c] = turn[c] * p[0] + turn[3 + c] * p[1];
        var deep = -(lamp[3 * i + 2] + move[2]);
        spot[2 * i] = f / aspect * (lamp[3 * i] + move[0]) / deep;
        spot[2 * i + 1] = f * (lamp[3 * i + 1] + move[1]) / deep;
      }
      values = {
        uProj: proj, uTurn: turn, uMove: move, uLamp: lamp, uSpot: spot, uHeat: s.heat, uRise: s.rise, uFlash: s.flash,
        uTime: s.time, uAspect: aspect, uNear: s.far / f * s.far / f, uSize: h / 210, uInside: 0,
        uGrain: 1 / 160                                // noise against banding
      };
      gl.viewport(0, 0, w, h);
      gl.clearColor(0, 0, 0, 0);
      gl.clear(gl.COLOR_BUFFER_BIT | gl.DEPTH_BUFFER_BIT);
      gl.enable(gl.BLEND);
      gl.disable(gl.CULL_FACE);
      gl.disable(gl.DEPTH_TEST);
      gl.blendFuncSeparate(gl.ONE, gl.ONE, gl.ONE, gl.ONE_MINUS_SRC_ALPHA);   // light adds up
      use(glowP, glowB); gl.drawArrays(gl.TRIANGLES, 0, 3);
      gl.enable(gl.DEPTH_TEST);
      gl.blendFunc(gl.ONE, gl.ONE_MINUS_SRC_ALPHA);
      use(maneP, maneB); gl.drawArrays(gl.TRIANGLES, 0, maneB.count);
      gl.enable(gl.CULL_FACE);
      values.uInside = 0.022;                        // the fire inside, then the plates around it
      use(bodyP, bodyB); gl.drawArrays(gl.TRIANGLES, 0, bodyB.count);
      gl.uniform1f(bodyP.at.uInside, 0); gl.drawArrays(gl.TRIANGLES, 0, bodyB.count);
      gl.disable(gl.CULL_FACE);
      gl.blendFuncSeparate(gl.ONE, gl.ONE, gl.ONE, gl.ONE_MINUS_SRC_ALPHA);
      gl.depthMask(false);
      use(sparkP, sparkB); gl.drawArrays(gl.POINTS, 0, sparkB.count);
      gl.depthMask(true);
    }
    (function wait() {
      if (parallel && !all.every(function (p) { return gl.getProgramParameter(p.id, parallel.COMPLETION_STATUS_KHR); })) return setTimeout(wait, 30);
      try { all.forEach(finish); } catch (e) { return ready(null); }
      ready(draw);
    })();
    return true;
  }

  // ------------------------------------------------------------------ the home page
  /** The camera of the hero. site/pictures.py draws the still with the same one. */
  var CAMERA_AT = { yaw: 0.30, pitch: 0.04, x: -0.02, y: -0.06, far: 2.62 };

  function perform(stage) {
    var canvas = document.createElement("canvas"), still = stage.querySelector("img"), hero = stage.closest("section") || stage;
    var count = { ops: hero.querySelector("[data-ops]"), sys: hero.querySelector("[data-sys]"), epoll: hero.querySelector("[data-epoll]") };
    var heat = new Float32Array(SEGMENTS), want = new Float32Array(SEGMENTS).fill(0.1);
    var scene = { heat: heat, yaw: 0, pitch: 0, x: CAMERA_AT.x, y: CAMERA_AT.y, far: CAMERA_AT.far, time: 0, rise: -1.6, flash: 0 };
    var look = { x: 0, y: 0, toX: 0, toY: 0 }, quality = 1;
    var ops = 0, calls = 0, queued = 0, due = 2.3, clock = 0, last = 0, frame = 0, seen = false, paused = false, slow = [], draw;

    function density() { return Math.min(window.devicePixelRatio || 1, 1.75) * quality; }
    function size() {
      var w = Math.round(stage.clientWidth * density()), h = Math.round(stage.clientHeight * density());
      if (canvas.width !== w || canvas.height !== h) { canvas.width = w; canvas.height = h; }
    }
    function say() {
      if (!count.ops) return;
      count.ops.textContent = ops.toLocaleString("en"); count.sys.textContent = calls.toLocaleString("en"); count.epoll.textContent = ops.toLocaleString("en");
    }
    // One turn of the loop, slowed down until an eye can follow it: tasks queue operations,
    // nothing has entered the kernel yet; then one system call sends them all.
    function loop() {
      if (clock < due) return;
      if (queued < SEGMENTS) {
        want[queued++] = 1; ops++;
        due = clock + (queued === SEGMENTS ? 0.42 : 0.06 + Math.random() * 0.17);
      } else {
        calls++; queued = 0; scene.flash = 1;
        for (var i = 0; i < SEGMENTS; i++) { heat[i] = 1.5; want[i] = 0.1; }
        due = clock + 0.75;
      }
      say();
    }
    function step(now) {
      frame = requestAnimationFrame(step);
      var dt = Math.min((now - last) / 1000, 0.05), took = now - last;
      last = now; clock += dt;
      if (clock > 3 && took < 250) adapt(took);
      if (!draw) return;
      loop();
      for (var i = 0; i < SEGMENTS; i++) heat[i] += (want[i] - heat[i]) * (1 - Math.exp(-dt * (want[i] > heat[i] ? 16 : 5)));
      scene.flash *= Math.exp(-dt * 6);
      look.x += (look.toX - look.x) * (1 - Math.exp(-dt * 3.2)); look.y += (look.toY - look.y) * (1 - Math.exp(-dt * 3.2));
      var up = Math.min(clock / 2.4, 1), ease = 1 - Math.pow(1 - up, 3);
      scene.rise = up < 1 ? -1.6 + 3.2 * (up * 0.5 + ease * 0.5) : 9;
      scene.time = clock;
      scene.yaw = CAMERA_AT.yaw + (1 - ease) * 0.55 + Math.sin(clock * 0.35) * 0.15 + look.x * 0.30;
      scene.pitch = CAMERA_AT.pitch + Math.sin(clock * 0.21) * 0.015 + look.y * 0.09;
      size(); draw(scene);
    }
    // A machine that cannot keep up gets fewer pixels, and then the still picture. Thirty frames
    // a second is keeping up: that is what a browser gives a phone that saves its battery.
    function adapt(took) {
      slow.push(took);
      if (slow.length < 45) return;
      var middle = slow.sort(function (a, b) { return a - b; })[22];
      slow = [];
      if (middle < 40) return;
      if (density() > 0.8) { quality *= 0.7; still.loading = "eager"; } else retire();
    }
    function run() {
      var go = seen && !paused && !document.hidden && draw;
      if (go && !frame) { last = performance.now(); slow = []; frame = requestAnimationFrame(step); }
      if (!go && frame) { cancelAnimationFrame(frame); frame = 0; }
    }
    function retire() {
      draw = null; run();
      canvas.remove(); button.remove();
      stage.classList.remove("is-live"); stage.classList.add("is-still");
      ops = SEGMENTS; calls = 1; say();
    }

    var button = document.createElement("button");
    button.type = "button"; button.className = "steed-stop"; button.textContent = "Pause";
    button.setAttribute("aria-label", "Pause the animation");
    button.addEventListener("click", function () {
      paused = !paused;
      button.textContent = paused ? "Play" : "Pause";
      button.setAttribute("aria-label", paused ? "Play the animation" : "Pause the animation");
      run();
    });

    function start(d) {
      if (!d) return stage.classList.add("is-still");
      draw = d;
      canvas.setAttribute("role", "img"); canvas.setAttribute("aria-label", still.alt);
      stage.appendChild(canvas); hero.appendChild(button);
      stage.classList.add("is-live");
      ops = calls = 0; say();
      canvas.addEventListener("webglcontextlost", retire);
      new IntersectionObserver(function (e) { seen = e[e.length - 1].isIntersecting; run(); }).observe(stage);
      document.addEventListener("visibilitychange", run);
      if (window.matchMedia("(hover: hover)").matches) hero.addEventListener("pointermove", function (e) {
        var r = hero.getBoundingClientRect();
        look.toX = (e.clientX - r.left) / r.width * 2 - 1; look.toY = (e.clientY - r.top) / r.height * 2 - 1;
      });
    }
    try { if (!renderer(canvas, { sparks: 700 }, start)) start(null); } catch (e) { start(null); }
  }

  window.giongHorse = { renderer: renderer, camera: CAMERA_AT };
  var stage = document.querySelector("[data-horse]");
  if (stage && !window.matchMedia("(prefers-reduced-motion: reduce)").matches) {
    requestAnimationFrame(function () { setTimeout(function () { perform(stage); }); });   // after the first paint
  }
})();
