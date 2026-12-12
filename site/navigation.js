const navigation = document.querySelector(".nav");
const toggle = navigation.querySelector(".nav-toggle");
const links = navigation.querySelector(".nav-links");

function setMenu(open) {
  toggle.setAttribute("aria-expanded", String(open));
  links.classList.toggle("open", open);
}

toggle.hidden = false;
toggle.addEventListener("click", () => setMenu(!links.classList.contains("open")));
navigation.addEventListener("keydown", (event) => {
  if (event.key === "Escape" && links.classList.contains("open")) {
    setMenu(false);
    toggle.focus();
  }
});
navigation.addEventListener("focusout", (event) => {
  if (!navigation.contains(event.relatedTarget)) setMenu(false);
});
links.addEventListener("click", () => setMenu(false));
