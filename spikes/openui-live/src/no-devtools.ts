// In development, `@openuidev/react-lang` mounts OpenUI's inspect widget, and the widget loads a
// script from cdn.jsdelivr.net (`@openuidev/devtools@0`, a floating version) into the page. This page
// holds a development token and draws what a model wrote, so it runs no code from a CDN: the widget
// checks this flag before it mounts, and the flag is set here. Import this file before anything that
// imports `@openuidev/react-lang`. A production build never has the widget.
(globalThis as { [key: symbol]: boolean })[Symbol.for("openui.devtools.autoMount")] = true;
