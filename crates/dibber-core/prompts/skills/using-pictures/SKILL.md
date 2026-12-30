---
name: using-pictures
description: "Put picture files on screen so they look made for the place: size, anchor, order, surfaces, and motion from one still picture"
metadata:
  dibber-roles: coder reviewer
---
# Using picture files well

Good pictures still look cheap when they are all one size, squashed, or
pasted on a grid. This holds for a web page, an app and a game alike.

## Size
- The ticket says how large each picture is on screen. The file is about twice
  that, so it always needs scaling. Without a size in the ticket, take half of
  the file's. Scale with one factor, never width and height apart.
- Hold it against the place it is in: what walks on a road is narrower than the
  road, and a building is larger than those who walk past it.
- Keep the sizes in one place in the code, as the height on screen of each
  thing. Compare them on a screenshot: what matters most is largest.
- Scale down smoothly. Only pixel art is drawn with hard pixels.

## Place
- A thing that stands on the ground is anchored at its feet, not at its
  middle, and may reach above its cell. Click areas follow the cell.
- Draw things in the order of their feet: the lower one is in front. Controls,
  panels and end screens lie above all of them, however many there are.
- Give standing things a soft dark ellipse at the feet, so they don't float.

## Surfaces
- Repeat a surface at its natural size over the whole area, not once per
  cell. A grid is shown only while someone places something.
- A road, a river or a card with a pattern is one continuous shape filled with
  the surface: a mask or a clip along its line, with round corners and a
  darker edge below it. Not a row of squares.
- Scatter props with a fixed seed, off the paths and away from controls, with
  small differences in size and flip.

## Motion from one still picture
- Walking: a small bob and a tilt of a few degrees. Turn around: flip it.
- Hit: a short squash and a light tint for less than a tenth of a second. The
  picture stays visible: filled with white it is a blob. Death: shrink, fade and particles.
- Built or added: pop in slightly too large, then settle.
- On a page, keep motion short and honour `prefers-reduced-motion`.

## Check
Take a screenshot with everything on it at once, and one with a panel or an end
screen open over that, and look at them as a user:
nothing stretched, cut, floating, blurry or hidden behind something else, and
text readable on top of every picture.
