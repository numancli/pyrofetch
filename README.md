<p align="center">
  <img src="assets/banner.png" width="100%" alt="Pyrofetch: fastfetch, forged in real time">
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#use">Use</a> ·
  <a href="#make-it-yours">Make it yours</a> ·
  <a href="#how-it-works">How it works</a> ·
  <a href="#limits">Limits</a>
</p>

# Pyrofetch

An animated front end for [fastfetch](https://github.com/fastfetch-cli/fastfetch). Embers feed a forge, a 3D logo (Arch on Linux, Apple on macOS) rises out of molten metal, and the strike sends a shockwave across the terminal that burns your system info into place.

It is a small 3D engine that draws with text. No image protocol, no pre-rendered frames, no Rust dependencies.

<p align="center">
  <img src="assets/demo.gif" width="100%" alt="The intro: a logo forged from molten metal, then a shockwave revealing system information">
</p>

## Install

You need Linux or macOS, [fastfetch](https://github.com/fastfetch-cli/fastfetch), Rust 1.82 or newer and a [Nerd Font](https://www.nerdfonts.com) for the icons. A truecolor terminal looks best; the built-in Terminal on macOS 15 and older gets a 256-colour version automatically.

```sh
git clone https://github.com/numancli/pyrofetch.git
cd pyrofetch
./install.sh
```

Or with cargo alone:

```sh
cargo install --git https://github.com/numancli/pyrofetch
```

For a short `ff` command, fish users can copy `shell/pyrofetch.fish` to `~/.config/fish/conf.d/`. In bash or zsh, add `alias pf=pyrofetch` (or any name you like).

## Use

| Command | What it does |
| --- | --- |
| `pyrofetch` | Plays the 4.6 second intro and leaves the result in your terminal |
| `pyrofetch live` | Keeps burning: a slow turn, live stats, and heat that follows your CPU load |
| `pyrofetch still` | Prints only the finished picture |

Any key skips the intro, and what you typed still reaches your prompt. In live mode, space strikes again and `q` quits.

<p align="center">
  <img src="assets/live.gif" width="100%" alt="Live mode: the logo turns slowly, then a strike sends out sparks and a shockwave">
</p>

## Make it yours

The panel is a normal fastfetch config, created at `~/.config/pyrofetch/panel.jsonc` on first run. Add, remove or reorder modules and the animation picks them up. Bars made of `━` get the molten fill.

Timing, resting angle, wave speed and gravity are constants at the top of [`src/main.rs`](src/main.rs).

| Variable | Effect |
| --- | --- |
| `PYROFETCH_CONFIG=path` | Use another panel |
| `PYROFETCH_BLOCKS=quad` | Use quadrant blocks if your terminal lacks sextants |
| `PYROFETCH_LOGO=apple` | Forge the `arch` or `apple` logo instead of your system's |
| `PYROFETCH_COLOR=256` | Use the 256-colour palette, or `truecolor` to force full colour |
| `PYROFETCH_SIZE=110x32` | Pretend the terminal has this size |

## How it works

1. **Facts.** Pyrofetch runs fastfetch with your panel and parses its coloured output into cells it can animate.
2. **Shape.** The logo outline becomes a signed distance field. Thickness grows with the distance from the edge, which gives the chiselled ridges.
3. **Light.** Each frame ray-marches that solid, four rays per pixel, with studio reflections, rim light and a heat model for the molten metal.
4. **Cells.** Every character cell holds 2×3 pixels drawn with a sextant block, in the two colours that fit best. Sparks, glow and the shockwave are braille dots, so transparent terminals stay transparent.
5. **Output.** Only changed cells are written, inside synchronized updates. The intro plays in the normal screen, so the result stays in your scrollback.

It adapts to the terminal too: narrow windows stack the logo above the panel, short ones drop blank lines, and resizing mid-animation carries on in the new layout.

## Limits

- Linux and macOS only.
- Arch and Apple are the only logos.
- On macOS, live mode shows CPU load but no temperature.
- Tested in Alacritty on Linux and Terminal on an Intel Mac. The Apple Silicon build is type-checked but has not been run. Other truecolor terminals should work; if the logo shows missing characters, try `PYROFETCH_BLOCKS=quad`.
- Colours set by number (such as the `colors` module) use Pyrofetch's own palette, not your terminal theme.
- Live mode used about a quarter of one core on an i5-8250U.

## License

[MIT](LICENSE) © Numan Hayder

Pyrofetch is an independent project, not affiliated with Arch Linux, Apple or fastfetch. The Arch Linux and Apple names and logos are trademarks of their owners. The GIFs above show made-up system details.
